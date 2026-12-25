//! Automatic log upload (README "Log upload"), ported from workstation-connect's `LogUploadLogic`:
//! the pure parts. Kotlin's `diag/LogUpload` flushes the log, schedules (WorkManager), does the
//! HTTP PUT and keeps the state (pending reasons, marker, recent uploads) in prefs. fastui uses
//! the same functions from Rust ([log_upload_prepare_files], own prefix and bucket).
//!
//! Marker = log file name + byte offset after the last uploaded line: AppLog only appends, files
//! are named by their start time, so "after the marker" = the rest of that file + every newer one.

use std::path::Path;

use crate::error::CoreError;
use crate::sigv4;

const HOST: &str = "cdn.rutgerpronk.com";
/// SeaweedFS ignores the region, but it's part of the signature: same as workstation-connect.
const REGION: &str = "us-east-1";
/// Body cap: the newest lines win.
const MAX_BODY: usize = 1_000_000;
/// Triggers within this window become one upload.
pub const DEBOUNCE_MS: i64 = 5_000;
/// Between two automatic attempts, failed ones too (crash excepted).
pub const MIN_INTERVAL_MS: i64 = 5 * 60_000;
/// Successful automatic uploads per rolling 24 h. Failed attempts don't count: offline (warnings
/// pile up) they would use up the day, and the first upload once back online would wait for hours.
pub const DAILY_CAP: usize = 12;
const DAY_MS: i64 = 24 * 3_600_000;

/// Why an upload happens. Order = order in the object key when several are merged.
#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LogUploadReason {
    /// Uncaught exception in the previous process, uploaded on the next start.
    Crash,
    /// A WARN or ERROR line was written, except the uploader's own (else a failed upload causes
    /// the next one). Repeats the log only counts (loops, offline) don't trigger again.
    Warn,
    /// Diagnostics → Upload logs: no debounce, no limits.
    Manual,
}

impl LogUploadReason {
    pub const ALL: [LogUploadReason; 3] = [LogUploadReason::Crash, LogUploadReason::Warn, LogUploadReason::Manual];

    pub fn key(self) -> &'static str {
        match self {
            LogUploadReason::Crash => "crash",
            LogUploadReason::Warn => "warn",
            LogUploadReason::Manual => "manual",
        }
    }

    /// Inverse of [Self::key]; None for unknown keys (reasons stored by an older build).
    pub fn from_key(key: &str) -> Option<LogUploadReason> {
        Self::ALL.into_iter().find(|r| r.key() == key)
    }
}

/// Where the last successful upload ended.
#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct LogMarker {
    /// File name in the log dir (`app-<start>.log`).
    pub file: String,
    pub offset: u64,
}

/// Everything about the device/app the header shows; the core adds reasons, time and log range.
#[derive(uniffi::Record, Debug, Clone)]
pub struct LogUploadInfo {
    /// `Build.MODEL`, part of the object key.
    pub model: String,
    /// Header lines ("app: …", "device: …").
    pub about: Vec<String>,
    /// Extra block after the header (Diagnostics results on a manual upload).
    pub extra: Option<String>,
    /// Line format, shown above the log lines.
    pub log_format: String,
}

#[derive(uniffi::Record, Debug, Clone)]
pub struct PreparedLogUpload {
    /// Object key in the bucket, `<prefix>/<model>/<YYYY-MM-DD>/<HHMMSS>-<reasons>.log`.
    pub key: String,
    pub body: Vec<u8>,
    /// Store after a successful PUT; None = no log files at all (keep the old one).
    pub marker: Option<LogMarker>,
    /// Log lines in the body.
    pub lines: u32,
    /// False: no marker or its file is gone (first upload, pruned), the body starts at the oldest kept line.
    pub since_marker: bool,
}

/// Write-only key (Fastify: BuildConfig; fastui: `~/.config/fastui-logs/env`). Not Debug: never log it.
#[derive(uniffi::Record, Clone)]
pub struct LogUploadCredentials {
    pub access_key: String,
    pub secret_key: String,
    pub bucket: String,
}

#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct HttpHeader {
    pub name: String,
    pub value: String,
}

/// A signed PUT: send `body` to `url` with exactly these headers (Host comes from the url).
#[derive(uniffi::Record, Debug, Clone)]
pub struct SignedPut {
    pub url: String,
    pub headers: Vec<HttpHeader>,
}

/// What set a [LogUploadDelay].
#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogUploadWait {
    Debounce,
    MinInterval,
    DailyCap,
}

#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct LogUploadDelay {
    pub delay_ms: i64,
    /// Anything but `Debounce` when the timer fires: still limited, wait again.
    pub wait: LogUploadWait,
}

/// When the next automatic upload may run. `recent`: epoch ms of earlier successful automatic
/// uploads; `last_attempt`: epoch ms of the last automatic attempt, failed or not.
#[uniffi::export]
pub fn log_upload_delay(recent: Vec<i64>, last_attempt: Option<i64>, reasons: Vec<LogUploadReason>, now_ms: i64) -> LogUploadDelay {
    let mut recent: Vec<i64> = recent.into_iter().filter(|t| now_ms - t < DAY_MS).collect();
    recent.sort_unstable();
    let mut delay = LogUploadDelay { delay_ms: DEBOUNCE_MS, wait: LogUploadWait::Debounce };
    let mut later = |ms: i64, wait: LogUploadWait| {
        if ms > delay.delay_ms {
            delay = LogUploadDelay { delay_ms: ms, wait };
        }
    };
    if let Some(last) = recent.last().copied().max(last_attempt)
        && !reasons.contains(&LogUploadReason::Crash)
    {
        later(last + MIN_INTERVAL_MS - now_ms, LogUploadWait::MinInterval);
    }
    if recent.len() >= DAILY_CAP {
        // Once the oldest counted upload leaves the window, there's room again.
        later(recent[recent.len() - DAILY_CAP] + DAY_MS - now_ms, LogUploadWait::DailyCap);
    }
    delay
}

/// `recent` plus a successful upload at `now_ms`, without entries older than the cap window.
#[uniffi::export]
pub fn log_upload_record(recent: Vec<i64>, now_ms: i64) -> Vec<i64> {
    let mut out: Vec<i64> = recent.into_iter().filter(|t| now_ms - t < DAY_MS).collect();
    out.push(now_ms);
    out.sort_unstable();
    out
}

/// Reads the log lines after `marker` from `dir` (AppLog's `filesDir/logs`) and builds the body:
/// header + newest [MAX_BODY] bytes of those lines. A line still being written stays for next time.
/// `prefix`: first object key segment (`fastify`).
#[uniffi::export]
pub fn log_upload_prepare(
    dir: String,
    prefix: String,
    marker: Option<LogMarker>,
    info: LogUploadInfo,
    reasons: Vec<LogUploadReason>,
    now_ms: i64,
) -> Result<PreparedLogUpload, CoreError> {
    let dir = Path::new(&dir);
    let files = app_log_files(dir)?;
    let start = start(&files, marker.as_ref(), |m| files.partition_point(|(name, _)| *name < m.file));
    prepare(dir, &files, start, &prefix, marker, info, reasons, now_ms)
}

/// [log_upload_prepare] for logs that aren't AppLog's: `files` in `dir`, oldest first (missing ones
/// skipped). A marker naming a file not in the list = everything. Renaming a file on rotation:
/// rename the marker's file too, else the new file with the old name counts as the marked one.
pub fn log_upload_prepare_files(
    dir: &Path,
    files: &[&str],
    prefix: &str,
    marker: Option<LogMarker>,
    info: LogUploadInfo,
    reasons: Vec<LogUploadReason>,
    now_ms: i64,
) -> Result<PreparedLogUpload, CoreError> {
    let mut found = Vec::new();
    for name in files {
        match std::fs::metadata(dir.join(name)) {
            Ok(meta) => found.push((name.to_string(), meta.len())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    let start = start(&found, marker.as_ref(), |_| 0);
    prepare(dir, &found, start, prefix, marker, info, reasons, now_ms)
}

#[allow(clippy::too_many_arguments)]
fn prepare(
    dir: &Path,
    files: &[(String, u64)],
    start: Start,
    prefix: &str,
    marker: Option<LogMarker>,
    info: LogUploadInfo,
    reasons: Vec<LogUploadReason>,
    now_ms: i64,
) -> Result<PreparedLogUpload, CoreError> {
    let collected = collect(dir, files, start, MAX_BODY)?;
    let label = reasons_label(&reasons);
    let mut head = String::new();
    for line in &info.about {
        head.push_str(line.trim_end());
        head.push('\n');
    }
    head.push_str(&format!("reason: {}\n", label.replace('_', ", ")));
    head.push_str(&format!("time: {}\n", iso_utc(now_ms)));
    let since = if collected.since_marker { "last upload" } else { "oldest kept log line (first upload or marker file pruned)" };
    head.push_str(&format!("log since: {since}"));
    if collected.cut > 0 {
        head.push_str(&format!(", {} older bytes cut", collected.cut));
    }
    head.push('\n');
    if let Some(extra) = &info.extra {
        head.push_str("\n==== diagnostics ====\n");
        head.push_str(extra.trim_end());
        head.push('\n');
    }
    head.push_str(&format!("\n==== app log ({}) ====\n", info.log_format));
    let mut body = head.into_bytes();
    body.extend_from_slice(&collected.text);
    Ok(PreparedLogUpload {
        key: object_key(prefix, &info.model, &label, now_ms),
        body,
        marker: collected.marker.or(marker),
        lines: collected.text.iter().filter(|b| **b == b'\n').count() as u32,
        since_marker: collected.since_marker,
    })
}

/// SigV4 headers for a PUT of `body` to `<bucket>/<key>` on the CDN's S3 endpoint.
#[uniffi::export]
pub fn log_upload_sign(creds: LogUploadCredentials, key: String, body: Vec<u8>, now_ms: i64) -> SignedPut {
    let uri = sigv4::encode_path(&format!("/{}/{key}", creds.bucket));
    let date = amz_date(now_ms);
    let hash = sigv4::sha256_hex(&body);
    let ctype = "text/plain; charset=utf-8";
    let auth = sigv4::authorization(
        &creds.access_key,
        &creds.secret_key,
        REGION,
        "s3",
        &date,
        &sigv4::Request {
            method: "PUT",
            uri: &uri,
            query: "",
            headers: &[("content-type", ctype), ("host", HOST), ("x-amz-content-sha256", &hash), ("x-amz-date", &date)],
            payload_sha256: &hash,
        },
    );
    let header = |name: &str, value: &str| HttpHeader { name: name.into(), value: value.into() };
    SignedPut {
        url: format!("https://{HOST}{uri}"),
        headers: vec![
            header("Content-Type", ctype),
            header("x-amz-content-sha256", &hash),
            header("x-amz-date", &date),
            header("Authorization", &auth),
        ],
    }
}

/// S3 error body → "<Code>: <Message>" only: the full body can echo the access key and string to sign.
#[uniffi::export]
pub fn log_upload_s3_error(body: String) -> String {
    let el = |name: &str| {
        let open = format!("<{name}>");
        let start = body.find(&open)? + open.len();
        let end = body[start..].find('<')? + start;
        Some(body[start..end].to_string())
    };
    let Some(code) = el("Code") else { return "no S3 error code".into() };
    let text = match el("Message") {
        Some(msg) => format!("{code}: {msg}"),
        None => code,
    };
    text.chars().take(200).collect()
}

/// `crash_warn`: deduped, in [LogUploadReason] order.
fn reasons_label(reasons: &[LogUploadReason]) -> String {
    let mut sorted = reasons.to_vec();
    sorted.sort();
    sorted.dedup();
    if sorted.is_empty() {
        return "unknown".into();
    }
    sorted.iter().map(|r| r.key()).collect::<Vec<_>>().join("_")
}

fn sanitize(s: &str) -> String {
    let out: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '_' }).collect();
    if out.is_empty() { "unknown".into() } else { out }
}

fn object_key(prefix: &str, model: &str, label: &str, epoch_ms: i64) -> String {
    let (y, mo, d, h, mi, s) = civil(epoch_ms);
    format!("{}/{}/{y:04}-{mo:02}-{d:02}/{h:02}{mi:02}{s:02}-{label}.log", sanitize(prefix), sanitize(model))
}

fn amz_date(epoch_ms: i64) -> String {
    let (y, mo, d, h, mi, s) = civil(epoch_ms);
    format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z")
}

fn iso_utc(epoch_ms: i64) -> String {
    let (y, mo, d, h, mi, s) = civil(epoch_ms);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// UTC (year, month, day, hour, minute, second); days → date per Howard Hinnant's `civil_from_days`.
fn civil(epoch_ms: i64) -> (i64, i64, i64, i64, i64, i64) {
    let secs = epoch_ms.div_euclid(1000);
    let (days, sod) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, sod / 3600, sod % 3600 / 60, sod % 60)
}

struct Collected {
    text: Vec<u8>,
    marker: Option<LogMarker>,
    since_marker: bool,
    /// Older bytes dropped to stay under the cap.
    cut: u64,
}

/// AppLog's `app-yyyyMMdd-HHmmss-SSS.log`.
fn is_log_file(name: &str) -> bool {
    let b = name.as_bytes();
    name.len() == 27
        && name.starts_with("app-")
        && name.ends_with(".log")
        && b[4..23].iter().enumerate().all(|(i, c)| if i == 8 || i == 15 { *c == b'-' } else { c.is_ascii_digit() })
}

/// AppLog's files in `dir` with their size, oldest first.
fn app_log_files(dir: &Path) -> Result<Vec<(String, u64)>, CoreError> {
    let mut files: Vec<(String, u64)> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_log_file(&name) {
            files.push((name, entry.metadata()?.len()));
        }
    }
    files.sort();
    Ok(files)
}

/// First file index, byte offset in it, and whether that is right after the marker.
type Start = (usize, u64, bool);

/// `missing`: first file index when the marker's file isn't there any more.
fn start(files: &[(String, u64)], marker: Option<&LogMarker>, missing: impl Fn(&LogMarker) -> usize) -> Start {
    match marker {
        None => (0, 0, false),
        Some(m) => match files.iter().position(|(name, _)| *name == m.file) {
            Some(i) if m.offset <= files[i].1 => (i, m.offset, true),
            // Shorter than the marker: not the file we read (rewritten), take it whole.
            Some(i) => (i, 0, false),
            None => (missing(m), 0, false),
        },
    }
}

fn collect(dir: &Path, files: &[(String, u64)], (first, offset, since_marker): Start, max: usize) -> Result<Collected, CoreError> {
    let mut parts: Vec<Vec<u8>> = Vec::new();
    let mut total = 0usize;
    let mut marker_out = None;
    // Newest first, stop once the cap is reached: the first upload doesn't read all 16 MB.
    for (i, (name, _)) in files.iter().enumerate().skip(first).rev() {
        let mut data = std::fs::read(dir.join(name))?;
        let start = if i == first { (offset as usize).min(data.len()) } else { 0 };
        data.drain(..start);
        if i == files.len() - 1 {
            let complete = data.iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1);
            data.truncate(complete);
            marker_out = Some(LogMarker { file: name.clone(), offset: (start + complete) as u64 });
        } else if data.last().is_some_and(|b| *b != b'\n') {
            data.push(b'\n');
        }
        total += data.len();
        parts.push(data);
        if total > max {
            break;
        }
    }
    if marker_out.is_none()
        && let Some((name, len)) = files.last()
    {
        marker_out = Some(LogMarker { file: name.clone(), offset: *len });
    }
    let mut text: Vec<u8> = parts.into_iter().rev().flatten().collect();
    let mut cut = 0u64;
    if text.len() > max {
        let from = text.len() - max;
        let line = text[from..].iter().position(|b| *b == b'\n').map_or(text.len(), |p| from + p + 1);
        // Counts what was read, not the older files skipped unread.
        cut = line as u64;
        text.drain(..line);
    }
    Ok(Collected { text, marker: marker_out, since_marker, cut })
}

#[cfg(test)]
mod tests {
    use super::*;
    use LogUploadReason::*;

    // 2026-11-23T21:04:09Z
    const T: i64 = 1_795_467_849_000;

    fn info() -> LogUploadInfo {
        LogUploadInfo { model: "Pixel 9".into(), about: vec!["app: v42".into()], extra: None, log_format: "local time".into() }
    }

    fn write(dir: &Path, name: &str, text: &str) {
        std::fs::write(dir.join(name), text).unwrap();
    }

    fn body_log(p: &PreparedLogUpload) -> String {
        String::from_utf8(p.body.clone()).unwrap().rsplit_once("====\n").unwrap().1.to_string()
    }

    const A: &str = "app-20261122-080000-000.log";
    const B: &str = "app-20261123-090000-000.log";

    #[test]
    fn dates() {
        assert_eq!(amz_date(T), "20261123T210409Z");
        assert_eq!(iso_utc(T), "2026-11-23T21:04:09Z");
        assert_eq!(amz_date(1_440_938_160_000), "20150830T123600Z");
        assert_eq!(amz_date(951_782_400_000), "20000229T000000Z");
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn object_keys() {
        assert_eq!(object_key("fastify", "Pixel 9", "crash", T), "fastify/Pixel_9/2026-11-23/210409-crash.log");
        assert_eq!(object_key("fastify", "a/b-c.d", "warn", T), "fastify/a_b-c.d/2026-11-23/210409-warn.log");
        assert_eq!(object_key("fastify", "", "manual", T), "fastify/unknown/2026-11-23/210409-manual.log");
        assert_eq!(reasons_label(&[Manual, Warn, Crash, Warn]), "crash_warn_manual");
        assert_eq!(reasons_label(&[]), "unknown");
    }

    #[test]
    fn keys_round_trip() {
        for r in LogUploadReason::ALL {
            assert_eq!(LogUploadReason::from_key(r.key()), Some(r));
        }
        assert_eq!(LogUploadReason::from_key("jam"), None);
    }

    #[test]
    fn s3_error_keeps_only_code_and_message() {
        let body = "<Error><Code>SignatureDoesNotMatch</Code><Message>nope</Message>\
                    <AWSAccessKeyId>AKIDSECRET</AWSAccessKeyId><StringToSign>x</StringToSign></Error>";
        assert_eq!(log_upload_s3_error(body.into()), "SignatureDoesNotMatch: nope");
        assert_eq!(log_upload_s3_error("<Error><Code>AccessDenied</Code></Error>".into()), "AccessDenied");
        assert_eq!(log_upload_s3_error("<html>AKIDSECRET</html>".into()), "no S3 error code");
    }

    #[test]
    fn signs_put() {
        let creds = LogUploadCredentials { access_key: "AKID".into(), secret_key: "SECRET".into(), bucket: "fastify-logs".into() };
        let put = log_upload_sign(creds, "fastify/Pixel_9/2026-11-23/210409-crash.log".into(), b"hi".to_vec(), T);
        assert_eq!(put.url, "https://cdn.rutgerpronk.com/fastify-logs/fastify/Pixel_9/2026-11-23/210409-crash.log");
        let get = |n: &str| put.headers.iter().find(|h| h.name == n).unwrap().value.clone();
        assert_eq!(get("x-amz-date"), "20261123T210409Z");
        assert_eq!(get("x-amz-content-sha256"), sigv4::sha256_hex(b"hi"));
        let auth = get("Authorization");
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKID/20261123/us-east-1/s3/aws4_request, \
                                  SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date, Signature="), "{auth}");
        assert!(!auth.contains("SECRET"));
    }

    #[test]
    fn delays() {
        let d = |recent: Vec<i64>, reasons: Vec<LogUploadReason>| log_upload_delay(recent, None, reasons, T);
        assert_eq!(d(vec![], vec![Warn]), LogUploadDelay { delay_ms: DEBOUNCE_MS, wait: LogUploadWait::Debounce });
        assert_eq!(d(vec![T - 60_000], vec![Warn]), LogUploadDelay { delay_ms: 4 * 60_000, wait: LogUploadWait::MinInterval });
        assert_eq!(d(vec![T - 60_000], vec![Crash, Warn]).delay_ms, DEBOUNCE_MS);
        assert_eq!(d(vec![T - 10 * 60_000], vec![Warn]).delay_ms, DEBOUNCE_MS);
        // Full day: wait until the oldest one is 24 h old.
        let full: Vec<i64> = (0..DAILY_CAP as i64).map(|i| T - DAY_MS + 3_600_000 * (i + 1)).collect();
        assert_eq!(d(full.clone(), vec![Crash]), LogUploadDelay { delay_ms: 3_600_000, wait: LogUploadWait::DailyCap });
        // Older than a day doesn't count.
        let old: Vec<i64> = (0..DAILY_CAP as i64).map(|i| T - DAY_MS - i).collect();
        assert_eq!(d(old, vec![Warn]).delay_ms, DEBOUNCE_MS);
        // A failed attempt holds the next one back, but doesn't use up the day.
        let a = |recent: Vec<i64>, last: i64| log_upload_delay(recent, Some(last), vec![Warn], T);
        assert_eq!(a(vec![], T - 60_000), LogUploadDelay { delay_ms: 4 * 60_000, wait: LogUploadWait::MinInterval });
        assert_eq!(a(vec![T - 4 * 60_000], T - 60 * 60_000).delay_ms, 60_000);
        assert_eq!(a(vec![], T - 10 * 60_000).delay_ms, DEBOUNCE_MS);
    }

    #[test]
    fn records_recent() {
        assert_eq!(log_upload_record(vec![T - DAY_MS - 1, T - 1000], T), vec![T - 1000, T]);
    }

    #[test]
    fn first_upload_takes_everything_and_skips_partial_line() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), A, "a1\na2\n");
        write(dir.path(), B, "b1\nb2 still writ");
        write(dir.path(), "other.txt", "nope\n");
        let p = log_upload_prepare(dir.path().to_string_lossy().into(), "fastify".into(), None, info(), vec![Warn, Crash], T).unwrap();
        assert_eq!(body_log(&p), "a1\na2\nb1\n");
        assert_eq!(p.lines, 3);
        assert!(!p.since_marker);
        assert_eq!(p.marker, Some(LogMarker { file: B.into(), offset: 3 }));
        assert_eq!(p.key, "fastify/Pixel_9/2026-11-23/210409-crash_warn.log");
        let body = String::from_utf8(p.body).unwrap();
        assert!(body.starts_with("app: v42\nreason: crash, warn\ntime: 2026-11-23T21:04:09Z\nlog since: oldest"), "{body}");
    }

    #[test]
    fn continues_after_marker() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_string_lossy().to_string();
        write(dir.path(), A, "a1\na2\n");
        let m = Some(LogMarker { file: A.into(), offset: 3 });
        let p = log_upload_prepare(d.clone(), "fastify".into(), m.clone(), info(), vec![Warn], T).unwrap();
        assert_eq!(body_log(&p), "a2\n");
        assert!(p.since_marker);
        assert_eq!(p.marker, Some(LogMarker { file: A.into(), offset: 6 }));
        write(dir.path(), B, "b1\n");
        let p = log_upload_prepare(d.clone(), "fastify".into(), m, info(), vec![Warn], T).unwrap();
        assert_eq!(body_log(&p), "a2\nb1\n");
        // Nothing new: empty log, marker stays put.
        let m = p.marker.clone();
        let p = log_upload_prepare(d, "fastify".into(), m.clone(), info(), vec![Warn], T).unwrap();
        assert_eq!(body_log(&p), "");
        assert_eq!(p.marker, m);
    }

    #[test]
    fn pruned_or_rewritten_marker_file() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_string_lossy().to_string();
        write(dir.path(), B, "b1\n");
        let gone = Some(LogMarker { file: A.into(), offset: 100 });
        let p = log_upload_prepare(d.clone(), "fastify".into(), gone, info(), vec![Warn], T).unwrap();
        assert_eq!(body_log(&p), "b1\n");
        assert!(!p.since_marker);
        let past_end = Some(LogMarker { file: B.into(), offset: 100 });
        let p = log_upload_prepare(d.clone(), "fastify".into(), past_end, info(), vec![Warn], T).unwrap();
        assert_eq!(body_log(&p), "b1\n");
        assert!(!p.since_marker);
        let newer = Some(LogMarker { file: "app-20261124-000000-000.log".into(), offset: 5 });
        let p = log_upload_prepare(d, "fastify".into(), newer.clone(), info(), vec![Warn], T).unwrap();
        assert_eq!(body_log(&p), "");
        assert_eq!(p.marker, Some(LogMarker { file: B.into(), offset: 3 }));
    }

    #[test]
    fn empty_dir_keeps_marker() {
        let dir = tempfile::tempdir().unwrap();
        let m = Some(LogMarker { file: A.into(), offset: 3 });
        let p = log_upload_prepare(dir.path().to_string_lossy().into(), "fastify".into(), m.clone(), info(), vec![Manual], T).unwrap();
        assert_eq!(p.marker, m);
        assert_eq!(p.lines, 0);
    }

    #[test]
    fn caps_to_newest_lines() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), A, "aaaa\nbbbb\n");
        write(dir.path(), B, "cccc\ndddd\n");
        let files = app_log_files(dir.path()).unwrap();
        let c = collect(dir.path(), &files, (0, 0, false), 12).unwrap();
        assert_eq!(c.text, b"cccc\ndddd\n");
        assert_eq!(c.cut, 10);
        assert_eq!(c.marker, Some(LogMarker { file: B.into(), offset: 10 }));
        let c = collect(dir.path(), &files, (0, 0, false), 7).unwrap();
        assert_eq!(c.text, b"dddd\n");
    }

    #[test]
    fn extra_block_and_file_names() {
        assert!(is_log_file(A));
        assert!(!is_log_file("app-20261122-080000-000.log.tmp"));
        assert!(!is_log_file("app-2026112x-080000-000.log"));
        let dir = tempfile::tempdir().unwrap();
        let mut i = info();
        i.extra = Some("OK  dns\n".into());
        let p = log_upload_prepare(dir.path().to_string_lossy().into(), "fastify".into(), None, i, vec![Manual], T).unwrap();
        assert!(String::from_utf8(p.body).unwrap().contains("==== diagnostics ====\nOK  dns\n\n==== app log"));
    }

    #[test]
    fn named_files_with_own_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let files = ["fastui.log.1", "fastui.log"];
        let prep = |m: Option<LogMarker>| log_upload_prepare_files(dir.path(), &files, "fastui", m, info(), vec![Manual], T).unwrap();
        write(dir.path(), "fastui.log", "a\nb\npart");
        let p = prep(None);
        assert_eq!(p.key, "fastui/Pixel_9/2026-11-23/210409-manual.log");
        assert_eq!(body_log(&p), "a\nb\n");
        assert_eq!(p.marker, Some(LogMarker { file: "fastui.log".into(), offset: 4 }));
        // Rotated at startup (marker renamed along), new lines in a fresh file.
        std::fs::rename(dir.path().join("fastui.log"), dir.path().join("fastui.log.1")).unwrap();
        write(dir.path(), "fastui.log", "c\n");
        let p = prep(Some(LogMarker { file: "fastui.log.1".into(), offset: 4 }));
        assert!(p.since_marker);
        assert_eq!(body_log(&p), "part\nc\n");
        // Marker on a file that's gone: everything that's left.
        let p = prep(Some(LogMarker { file: "old.log".into(), offset: 1 }));
        assert!(!p.since_marker);
        assert_eq!(body_log(&p), "a\nb\npart\nc\n");
    }
}
