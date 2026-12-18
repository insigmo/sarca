//! Segmented, resumable file download.
//!
//! A file the server answers with `206` is fetched as up to
//! [`PARALLEL_DOWNLOAD_PARTS`] byte ranges, all written at their final offsets
//! into one preallocated partial file next to the destination, and renamed into
//! place once every range is on disk. Three properties follow from that layout:
//!
//! - **A range that fails is retried on its own.** A dropped connection, a stall
//!   or a gateway error re-requests only the bytes that range still lacks, with
//!   exponential backoff. The retry budget counts consecutive failures that
//!   delivered nothing, so a flaky link that keeps making progress finishes.
//! - **A download that fails can resume.** Each range records how far it got in
//!   a small state file, but only after those bytes are synced to disk, so the
//!   record never claims data that a crash could lose. The next attempt reuses
//!   the partial when the server still serves the same content, which its
//!   `ETag` proves; anything else starts over.
//! - **No assembly step.** The ranges are not copied into the destination
//!   afterwards, so a download writes each byte once and needs the file's size
//!   in free space, not twice that.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use futures::{StreamExt, TryStreamExt};
use reqwest::header::{CONTENT_RANGE, ETAG, RANGE};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Mutex;
use tracing::warn;
use uuid::Uuid;

use super::{
    failure_scope, next_frame_before_idle, FailureScope, SarcaApi, PARALLEL_DOWNLOAD_PARTS,
    PARALLEL_DOWNLOAD_THRESHOLD_BYTES, TRANSFER_MAX_TIMEOUT,
};

/// Suffix of the partial file a download writes into before the final rename.
const PARTIAL_SUFFIX: &str = ".sarca-dl";

/// Suffix of the resume record kept beside the partial file.
const STATE_SUFFIX: &str = ".sarca-dl.json";

/// Marker in the name of the scratch files older clients wrote
/// (`dest.with_extension("sarca-part-…")`). Still recognised so a leftover from
/// one of them is never mistaken for a user's file.
const LEGACY_PART_MARKER: &str = ".sarca-part-";

/// Bumped whenever [`ResumeState`]'s meaning changes; a record with another
/// version is discarded rather than trusted.
const RESUME_STATE_VERSION: u32 = 1;

/// How many bytes a range writes between two durable checkpoints. Each
/// checkpoint costs an `fsync`, so this trades a little re-download after a
/// crash against disk flushes during the transfer.
#[cfg(not(test))]
const CHECKPOINT_BYTES: u64 = 8 * 1024 * 1024;
#[cfg(test)]
const CHECKPOINT_BYTES: u64 = 1024 * 1024;

/// Consecutive failures without a single new byte before a range gives up.
const SEGMENT_MAX_RETRIES: u32 = 5;

/// First retry delay of a range; doubles per consecutive failure.
#[cfg(not(test))]
const SEGMENT_RETRY_BASE: Duration = Duration::from_secs(1);
#[cfg(test)]
const SEGMENT_RETRY_BASE: Duration = Duration::from_millis(10);

/// Ceiling of one retry delay.
const SEGMENT_RETRY_MAX: Duration = Duration::from_secs(15);

/// Whether `path` is one of the scratch files a download leaves while it is in
/// flight or waiting to resume. A folder scan must skip these: a binding that
/// uploads every file would otherwise send a half-written download, or its
/// resume record, to the server as if the user had put it there.
pub fn is_download_scratch_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.ends_with(PARTIAL_SUFFIX)
        || name.ends_with(STATE_SUFFIX)
        || name.contains(LEGACY_PART_MARKER)
}

/// One byte range of the file: `[start, end)`, with everything before `pos`
/// already written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Segment {
    start: u64,
    pos: u64,
    end: u64,
}

impl Segment {
    fn is_done(&self) -> bool {
        self.pos >= self.end
    }
}

/// What a resumed download must match to reuse its partial file.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ResumeState {
    version: u32,
    url: String,
    total_len: u64,
    etag: String,
    /// `pos` here is the *durable* position: bytes before it were synced.
    segments: Vec<Segment>,
}

/// The content changed on the server between two requests of one download.
/// Typed so the retry loop knows that trying again cannot help: the bytes on
/// disk belong to another version of the file.
#[derive(Debug)]
struct ContentChanged;

impl std::fmt::Display for ContentChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "the file changed on the server during the download. It will be downloaded again.",
        )
    }
}

impl std::error::Error for ContentChanged {}

/// A range response ended before it delivered the bytes it promised.
#[derive(Debug)]
pub(super) struct RangeEndedEarly;

impl std::fmt::Display for RangeEndedEarly {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "the server closed the download before sending the whole file. It will be retried.",
        )
    }
}

impl std::error::Error for RangeEndedEarly {}

/// The two scratch paths that belong to one destination.
struct ScratchPaths {
    partial: PathBuf,
    state: PathBuf,
}

impl ScratchPaths {
    /// Appends to the full file name instead of replacing its extension, so
    /// `clip.mp4` and `clip.mov` in one folder never share a partial.
    fn for_dest(dest: &Path) -> Result<Self> {
        let name = dest.file_name().with_context(|| {
            format!("download destination has no file name: {}", dest.display())
        })?;
        let with_suffix = |suffix: &str| {
            let mut n = name.to_os_string();
            n.push(suffix);
            dest.with_file_name(n)
        };
        Ok(Self {
            partial: with_suffix(PARTIAL_SUFFIX),
            state: with_suffix(STATE_SUFFIX),
        })
    }

    async fn discard(&self) {
        let _ = tokio::fs::remove_file(&self.partial).await;
        let _ = tokio::fs::remove_file(&self.state).await;
    }
}

/// Splits a fresh download into at most [`PARALLEL_DOWNLOAD_PARTS`] ranges, one
/// per [`PARALLEL_DOWNLOAD_THRESHOLD_BYTES`] of file, so a small file is a
/// single range.
fn plan_segments(total_len: u64) -> Vec<Segment> {
    let parts = PARALLEL_DOWNLOAD_PARTS
        .min(total_len.div_ceil(PARALLEL_DOWNLOAD_THRESHOLD_BYTES))
        .max(1);
    let part_size = total_len.div_ceil(parts);
    (0..parts)
        .map(|i| {
            let start = i * part_size;
            let end = (start + part_size).min(total_len);
            Segment {
                start,
                pos: start,
                end,
            }
        })
        .filter(|s| s.start < s.end)
        .collect()
}

/// Delay before retry number `attempt` (0-based): doubling from
/// [`SEGMENT_RETRY_BASE`], capped at [`SEGMENT_RETRY_MAX`], plus up to a
/// quarter of jitter so the ranges of one download do not retry in lockstep.
fn retry_delay(attempt: u32) -> Duration {
    let base = SEGMENT_RETRY_BASE
        .saturating_mul(1u32 << attempt.min(16))
        .min(SEGMENT_RETRY_MAX);
    let jitter_span = (base.as_millis() as u64 / 4).max(1);
    let jitter = (Uuid::new_v4().as_u128() % u128::from(jitter_span)) as u64;
    base + Duration::from_millis(jitter)
}

/// Whether a failed range request is worth repeating. Only link trouble is:
/// a refused session, a changed file or a local disk error will fail the same
/// way again.
fn is_retryable(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if cause.is::<ContentChanged>() {
            return false;
        }
        if let Some(status) = cause
            .downcast_ref::<reqwest::Error>()
            .and_then(|e| e.status())
        {
            if matches!(status.as_u16(), 401 | 403) {
                return false;
            }
        }
    }
    failure_scope(err) == FailureScope::Link
}

/// The strong validator from a response, if it has one. A weak `W/` tag
/// promises only equivalent content, not identical bytes, so it cannot vouch
/// for splicing two responses together.
fn strong_etag(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.starts_with("W/"))
        .map(str::to_owned)
}

/// Reads `<start>-<end>/<total>` out of a `Content-Range` value.
fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    Some((
        start.trim().parse().ok()?,
        end.trim().parse().ok()?,
        total.trim().parse().ok()?,
    ))
}

/// Creates the partial file afresh at its final size. Removing first means a
/// symlink planted at the partial's path is replaced, never written through,
/// and `create_new` refuses one that appears in between.
async fn create_partial(path: &Path, total_len: u64) -> Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("remove stale {}", path.display())),
    }
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
        .with_context(|| format!("create {}", path.display()))?;
    let file = file.into_std().await;
    mark_sparse(&file);
    file.set_len(total_len)
        .with_context(|| format!("preallocate {}", path.display()))?;
    Ok(())
}

/// On NTFS, writing far into a file that is not sparse first zero-fills
/// everything before that offset, synchronously, so the range that starts at
/// three quarters of a large file would wait for the disk to write three
/// quarters of it in zeros. A sparse file skips that. Best effort: a volume
/// that cannot do sparse files (FAT32, exFAT) just pays the zero-fill.
#[cfg(windows)]
fn mark_sparse(file: &std::fs::File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    use windows_sys::Win32::System::IO::DeviceIoControl;

    let mut returned = 0u32;
    // SAFETY: the handle is owned by `file` and stays open for the call; the
    // control code takes no input or output buffer, and no OVERLAPPED is
    // passed, so the call is synchronous.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        tracing::debug!(error = %std::io::Error::last_os_error(), "could not mark download sparse");
    }
}

/// Elsewhere `set_len` already leaves a hole that costs nothing until written.
#[cfg(not(windows))]
fn mark_sparse(_file: &std::fs::File) {}

/// The resume record for `dest`, if it describes exactly this download and its
/// partial file is still a regular file of the right size.
async fn load_resume(
    paths: &ScratchPaths,
    url: &str,
    total_len: u64,
    etag: &str,
) -> Option<Vec<Segment>> {
    let raw = tokio::fs::read(&paths.state).await.ok()?;
    let state: ResumeState = serde_json::from_slice(&raw).ok()?;
    if state.version != RESUME_STATE_VERSION
        || state.url != url
        || state.total_len != total_len
        || state.etag != etag
    {
        return None;
    }
    let consistent = !state.segments.is_empty()
        && state
            .segments
            .iter()
            .all(|s| s.start <= s.pos && s.pos <= s.end && s.end <= total_len);
    if !consistent {
        return None;
    }
    let meta = tokio::fs::symlink_metadata(&paths.partial).await.ok()?;
    if !meta.file_type().is_file() || meta.len() != total_len {
        return None;
    }
    Some(state.segments)
}

/// Writes the resume record through a temp file and a rename, so a crash
/// mid-write leaves the previous record rather than a torn one.
async fn persist_state(path: &Path, state: &ResumeState) -> Result<()> {
    // Named to end in STATE_SUFFIX too, so a folder scan skips it even if a
    // crash leaves it behind.
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".{}{STATE_SUFFIX}", Uuid::new_v4().simple()));
    let tmp = path.with_file_name(tmp_name);
    let body = serde_json::to_vec(state)?;
    tokio::fs::write(&tmp, body).await?;
    if let Err(e) = tokio::fs::rename(&tmp, path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e.into());
    }
    Ok(())
}

/// Shared between the ranges of one download.
struct Progress {
    state: ResumeState,
    /// Where to persist the record, or `None` when this download cannot resume
    /// (no validator, or too small to be worth it).
    state_path: Option<PathBuf>,
}

impl Progress {
    /// Records that range `idx` has everything before `durable_pos` on disk.
    async fn record(&mut self, idx: usize, durable_pos: u64) {
        let seg = &mut self.state.segments[idx];
        if durable_pos <= seg.pos {
            return;
        }
        seg.pos = durable_pos;
        if let Some(path) = &self.state_path {
            if let Err(e) = persist_state(path, &self.state).await {
                // Losing a checkpoint costs re-downloading a little after a
                // crash; failing the download for it would cost all of it.
                warn!(path = %path.display(), error = %e, "could not save download progress");
            }
        }
    }
}

/// Context every range of one download shares.
struct Job<'a> {
    url: &'a str,
    total_len: u64,
    etag: Option<&'a str>,
    partial: &'a Path,
    progress: &'a Mutex<Progress>,
}

impl SarcaApi {
    /// Downloads `url` (already probed: `total_len` bytes, served as `206`)
    /// into `dest`. See the module docs for the layout.
    pub(super) async fn download_segmented(
        &self,
        url: &str,
        total_len: u64,
        etag: Option<String>,
        dest: &Path,
    ) -> Result<()> {
        let paths = ScratchPaths::for_dest(dest)?;
        let resumable_etag = etag
            .as_deref()
            .filter(|_| total_len >= PARALLEL_DOWNLOAD_THRESHOLD_BYTES);

        let resumed = match resumable_etag {
            Some(tag) => load_resume(&paths, url, total_len, tag).await,
            None => None,
        };
        let segments = match resumed {
            Some(segments) => {
                let have: u64 = segments.iter().map(|s| s.pos - s.start).sum();
                tracing::info!(
                    dest = %dest.display(),
                    have,
                    total_len,
                    "resuming download"
                );
                segments
            }
            None => {
                paths.discard().await;
                create_partial(&paths.partial, total_len).await?;
                plan_segments(total_len)
            }
        };

        let progress = Mutex::new(Progress {
            state: ResumeState {
                version: RESUME_STATE_VERSION,
                url: url.to_owned(),
                total_len,
                etag: resumable_etag.unwrap_or_default().to_owned(),
                segments: segments.clone(),
            },
            state_path: resumable_etag.map(|_| paths.state.clone()),
        });
        let job = Job {
            url,
            total_len,
            etag: etag.as_deref(),
            partial: &paths.partial,
            progress: &progress,
        };

        let pending: Vec<(usize, Segment)> = segments
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, s)| !s.is_done())
            .collect();
        let width = pending.len().max(1);
        let fetched = futures::stream::iter(pending.into_iter().map(|(idx, seg)| {
            let job = &job;
            async move { self.fetch_segment(job, idx, seg).await }
        }))
        .buffer_unordered(width)
        .try_collect::<Vec<()>>()
        .await;

        if let Err(e) = fetched {
            let changed = e.chain().any(|c| c.is::<ContentChanged>());
            if changed || resumable_etag.is_none() {
                paths.discard().await;
            }
            return Err(e);
        }

        let finish = async {
            let file = tokio::fs::OpenOptions::new()
                .write(true)
                .open(&paths.partial)
                .await
                .with_context(|| format!("open {}", paths.partial.display()))?;
            file.sync_all().await?;
            let len = file.metadata().await?.len();
            drop(file);
            if len != total_len {
                bail!(
                    "download of {} is {len} bytes, expected {total_len}",
                    dest.display()
                );
            }
            // `rename` replaces a symlink at `dest` rather than following it.
            tokio::fs::rename(&paths.partial, dest)
                .await
                .with_context(|| format!("write {}", dest.display()))
        }
        .await;
        // Either the partial is in place, or it is not trustworthy enough to
        // resume from: in both cases the scratch files have served their turn.
        paths.discard().await;
        finish
    }

    /// Fetches what range `idx` still lacks, retrying on link trouble.
    async fn fetch_segment(&self, job: &Job<'_>, idx: usize, mut seg: Segment) -> Result<()> {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(job.partial)
            .await
            .with_context(|| format!("open {}", job.partial.display()))?;
        let mut failures = 0u32;
        loop {
            let before = seg.pos;
            let result = self.stream_range(job, idx, &mut seg, &mut file).await;
            // Whatever arrived is kept, success or not: sync it and record it
            // so a crash during the backoff below does not lose it.
            let synced = checkpoint(&mut file, job, idx, seg.pos).await;
            match result {
                Ok(()) => return synced,
                Err(e) => {
                    synced?;
                    if seg.pos > before {
                        failures = 0;
                    }
                    if !is_retryable(&e) || failures >= SEGMENT_MAX_RETRIES {
                        return Err(e);
                    }
                    let delay = retry_delay(failures);
                    failures += 1;
                    warn!(
                        url = job.url,
                        range_start = seg.pos,
                        range_end = seg.end,
                        attempt = failures,
                        delay_ms = delay.as_millis() as u64,
                        error = %format!("{e:#}"),
                        "download range failed, retrying"
                    );
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    /// One request for `[seg.pos, seg.end)`, written at its offset. Advances
    /// `seg.pos` as bytes land, and checkpoints every [`CHECKPOINT_BYTES`].
    async fn stream_range(
        &self,
        job: &Job<'_>,
        idx: usize,
        seg: &mut Segment,
        file: &mut tokio::fs::File,
    ) -> Result<()> {
        if seg.is_done() {
            return Ok(());
        }
        let range = format!("bytes={}-{}", seg.pos, seg.end - 1);
        let resp = self
            .send_authed("GET", job.url, |client, version| {
                client
                    .get(job.url)
                    .version(version)
                    .header(RANGE, range.as_str())
                    .timeout(TRANSFER_MAX_TIMEOUT)
            })
            .await?
            .error_for_status()?;

        if resp.status() != StatusCode::PARTIAL_CONTENT {
            // A full body where a range was asked for means something between
            // us and the server dropped `Range`; splicing it in at `pos` would
            // corrupt the file.
            bail!(
                "server answered {} to a range request for {}",
                resp.status(),
                job.url
            );
        }
        if let (Some(want), Some(got)) = (job.etag, strong_etag(resp.headers())) {
            if want != got {
                return Err(anyhow::Error::new(ContentChanged));
            }
        }
        let content_range = resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range);
        match content_range {
            Some((start, _, total)) if start == seg.pos && total == job.total_len => {}
            Some((_, _, total)) if total != job.total_len => {
                return Err(anyhow::Error::new(ContentChanged));
            }
            other => bail!("server answered range {range} with Content-Range {other:?}"),
        }

        file.seek(std::io::SeekFrom::Start(seg.pos)).await?;
        let mut since_checkpoint = 0u64;
        let mut stream = resp.bytes_stream();
        while let Some(frame) = next_frame_before_idle(&mut stream, "download").await? {
            let room = seg.end - seg.pos;
            let take = (frame.len() as u64).min(room) as usize;
            file.write_all(&frame[..take]).await?;
            seg.pos += take as u64;
            since_checkpoint += take as u64;
            if since_checkpoint >= CHECKPOINT_BYTES {
                checkpoint(file, job, idx, seg.pos).await?;
                since_checkpoint = 0;
            }
            if seg.is_done() {
                return Ok(());
            }
        }
        Err(anyhow::Error::new(RangeEndedEarly))
    }
}

/// Syncs `file` and records `pos` as durable for range `idx`.
async fn checkpoint(file: &mut tokio::fs::File, job: &Job<'_>, idx: usize, pos: u64) -> Result<()> {
    file.flush().await?;
    file.sync_data().await?;
    job.progress.lock().await.record(idx, pos).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex as StdMutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    const TOTAL: usize = PARALLEL_DOWNLOAD_THRESHOLD_BYTES as usize;

    fn payload(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    /// What the test server does with one request.
    #[derive(Clone, Copy, Debug)]
    enum Reply {
        /// Serve the requested range in full.
        Full,
        /// Promise the full range but close after this many body bytes.
        CutAfter(usize),
        /// Answer `500` with no body.
        ServerError,
    }

    struct TestServer {
        url: String,
        /// `(start, end)` of every request, in arrival order (the probe too).
        ranges: Arc<StdMutex<Vec<(usize, usize)>>>,
    }

    /// A bare HTTP/1.1 server over `data`. `decide` picks the reply for the
    /// request number `n` (0 is the probe) and its range; `etag` is sent on
    /// every answer when set.
    async fn serve(
        data: Vec<u8>,
        etag: Option<&'static str>,
        decide: impl Fn(usize, usize, usize) -> Reply + Send + Sync + 'static,
    ) -> TestServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ranges = Arc::new(StdMutex::new(Vec::new()));
        let seen = ranges.clone();
        let data = Arc::new(data);
        let decide = Arc::new(decide);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let data = data.clone();
                let seen = seen.clone();
                let decide = decide.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let (start, end) = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split_once(':').map(|(_, v)| v.trim().to_owned()))
                        .as_deref()
                        .and_then(|v| v.strip_prefix("bytes="))
                        .and_then(|v| v.split_once('-'))
                        .map(|(s, e)| (s.parse::<usize>().unwrap(), e.parse::<usize>().unwrap()))
                        .unwrap_or((0, data.len() - 1));
                    let end = end.min(data.len() - 1);
                    let number = {
                        let mut seen = seen.lock().unwrap();
                        seen.push((start, end));
                        seen.len() - 1
                    };
                    let etag_line = etag.map(|t| format!("ETag: {t}\r\n")).unwrap_or_default();
                    let reply = decide(number, start, end);
                    if let Reply::ServerError = reply {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        return;
                    }
                    let slice = &data[start..=end];
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\n{etag_line}Content-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len(),
                        slice.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let body = match reply {
                        Reply::CutAfter(n) => &slice[..n.min(slice.len())],
                        _ => slice,
                    };
                    let _ = sock.write_all(body).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        TestServer {
            url: format!("http://{addr}"),
            ranges,
        }
    }

    /// The files in `dir` that this code could have made: the destination and
    /// our scratch files. Anything else is ignored, because on Windows a
    /// virus scanner may drop its own `*.tmp` beside a freshly written file.
    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name() == "big.bin" || is_download_scratch_file(&e.path()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn scratch_files_are_recognised_and_user_files_are_not() {
        assert!(is_download_scratch_file(Path::new("a/clip.mp4.sarca-dl")));
        assert!(is_download_scratch_file(Path::new(
            "a/clip.mp4.sarca-dl.json"
        )));
        assert!(is_download_scratch_file(Path::new(
            "a/clip.sarca-part-0-0123456789abcdef"
        )));
        assert!(!is_download_scratch_file(Path::new("a/clip.mp4")));
        assert!(!is_download_scratch_file(Path::new("a/sarca-dl.txt")));
    }

    #[test]
    fn plan_covers_the_file_exactly_once() {
        for total in [
            1u64,
            5,
            TOTAL as u64,
            TOTAL as u64 * 3 + 7,
            TOTAL as u64 * 40,
        ] {
            let segs = plan_segments(total);
            assert!(!segs.is_empty() && segs.len() as u64 <= PARALLEL_DOWNLOAD_PARTS);
            assert_eq!(segs[0].start, 0);
            assert_eq!(segs.last().unwrap().end, total);
            for pair in segs.windows(2) {
                assert_eq!(pair[0].end, pair[1].start, "ranges must abut: {segs:?}");
            }
        }
    }

    #[test]
    fn retry_delay_doubles_and_is_capped() {
        assert!(retry_delay(0) >= SEGMENT_RETRY_BASE);
        assert!(retry_delay(3) >= SEGMENT_RETRY_BASE * 8);
        assert!(retry_delay(30) <= SEGMENT_RETRY_MAX + SEGMENT_RETRY_MAX / 4);
    }

    #[test]
    fn content_range_is_parsed() {
        assert_eq!(parse_content_range("bytes 5-9/10"), Some((5, 9, 10)));
        assert_eq!(parse_content_range("bytes */10"), None);
    }

    /// A range whose connection drops mid-body is re-requested from where it
    /// stopped, and the download still produces the exact bytes.
    #[tokio::test]
    async fn a_range_that_drops_is_retried_from_where_it_stopped() {
        let data = payload(TOTAL * 2);
        let cut_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = cut_once.clone();
        let server = serve(data.clone(), Some("\"v1\""), move |n, _, _| {
            if n > 0 && !flag.swap(true, std::sync::atomic::Ordering::SeqCst) {
                Reply::CutAfter(1_500_000)
            } else {
                Reply::Full
            }
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("big.bin");
        let api = SarcaApi::new(&server.url, "t");
        api.download_to(Uuid::nil(), "big.bin", &dest)
            .await
            .expect("a dropped range must be retried, not fail the download");

        assert_eq!(tokio::fs::read(&dest).await.unwrap(), data);
        assert_eq!(entries(dir.path()), vec!["big.bin".to_owned()]);
        let ranges = server.ranges.lock().unwrap().clone();
        // Two 8 MiB ranges; whichever one was cut resumes 1.5 MB into itself.
        let resumed_mid_range = ranges
            .iter()
            .skip(1)
            .any(|&(start, _)| start == 1_500_000 || start == TOTAL + 1_500_000);
        assert!(
            resumed_mid_range,
            "the retry must ask only for the missing tail: {ranges:?}"
        );
    }

    /// A download that runs out of retries keeps what it has; the next attempt
    /// asks only for the rest.
    #[tokio::test]
    async fn a_failed_download_resumes_instead_of_starting_over() {
        let data = payload(TOTAL);
        let healthy = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate = healthy.clone();
        let served_cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cut = served_cut.clone();
        let server = serve(data.clone(), Some("\"v1\""), move |n, _, _| {
            use std::sync::atomic::Ordering::SeqCst;
            if n == 0 || gate.load(SeqCst) {
                Reply::Full
            } else if !cut.swap(true, SeqCst) {
                Reply::CutAfter(3 * 1024 * 1024)
            } else {
                Reply::ServerError
            }
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("big.bin");
        let api = SarcaApi::new(&server.url, "t");
        api.download_to(Uuid::nil(), "big.bin", &dest)
            .await
            .expect_err("a server that keeps failing must fail the download");
        assert!(!dest.exists());
        assert_eq!(
            entries(dir.path()),
            vec![
                "big.bin.sarca-dl".to_owned(),
                "big.bin.sarca-dl.json".to_owned()
            ],
            "the partial and its record must survive for the next attempt"
        );

        healthy.store(true, std::sync::atomic::Ordering::SeqCst);
        let before = server.ranges.lock().unwrap().len();
        api.download_to(Uuid::nil(), "big.bin", &dest)
            .await
            .expect("the second attempt must finish");

        assert_eq!(tokio::fs::read(&dest).await.unwrap(), data);
        assert_eq!(entries(dir.path()), vec!["big.bin".to_owned()]);
        let ranges = server.ranges.lock().unwrap().clone();
        let resumed = &ranges[before + 1..];
        assert_eq!(
            resumed,
            &[(3 * 1024 * 1024, TOTAL - 1)],
            "the resumed attempt must ask only for the bytes it lacks"
        );
    }

    /// A record left by another version of the file is not trusted.
    #[tokio::test]
    async fn a_changed_file_is_downloaded_from_scratch() {
        let data = payload(TOTAL);
        let server = serve(data.clone(), Some("\"v2\""), |_, _, _| Reply::Full).await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("big.bin");
        let url = format!(
            "{}/api/storages/{}/files/download/big.bin",
            server.url,
            Uuid::nil()
        );

        let paths = ScratchPaths::for_dest(&dest).unwrap();
        std::fs::write(&paths.partial, vec![0xAA; TOTAL]).unwrap();
        let stale = ResumeState {
            version: RESUME_STATE_VERSION,
            url,
            total_len: TOTAL as u64,
            etag: "\"v1\"".to_owned(),
            segments: vec![Segment {
                start: 0,
                pos: TOTAL as u64 - 10,
                end: TOTAL as u64,
            }],
        };
        std::fs::write(&paths.state, serde_json::to_vec(&stale).unwrap()).unwrap();

        let api = SarcaApi::new(&server.url, "t");
        api.download_to(Uuid::nil(), "big.bin", &dest)
            .await
            .expect("download must succeed");

        assert_eq!(tokio::fs::read(&dest).await.unwrap(), data);
        assert_eq!(entries(dir.path()), vec!["big.bin".to_owned()]);
        let ranges = server.ranges.lock().unwrap().clone();
        assert_eq!(ranges[1], (0, TOTAL - 1), "must start over: {ranges:?}");
    }

    /// Without a validator nothing proves the next attempt sees the same
    /// bytes, so a failure leaves nothing behind to resume from.
    #[tokio::test]
    async fn without_an_etag_a_failure_leaves_no_scratch_files() {
        let data = payload(TOTAL);
        let server = serve(data, None, |n, _, _| {
            if n == 0 {
                Reply::Full
            } else {
                Reply::ServerError
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("big.bin");
        let api = SarcaApi::new(&server.url, "t");
        api.download_to(Uuid::nil(), "big.bin", &dest)
            .await
            .expect_err("must fail");
        assert!(entries(dir.path()).is_empty(), "{:?}", entries(dir.path()));
    }
}
