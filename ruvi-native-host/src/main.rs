use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use ruvic::backend::native::NativeMediaBackend;
use ruvic::backend::native::audio_transcode::{
    parse_smart_title_metadata, write_id3v23_to_mp3_file,
};
use ruvic::backend::native::container_probe::probe_media_file;
use ruvic::backend::native::dual_mux::inject_fmp4_itunes_metadata_file;
use ruvic::backend::{MediaBackend, ProgressSink, ProgressUpdate};
use ruvic::config::RuvicConfig;
use ruvic::operations::extract_audio::{ExtractAudioRequest, execute_extract_audio_with_sink};
use ruvic::operations::remux::{RemuxRequest, execute_remux};
use ruvic::operations::trim::{TrimRequest, execute_trim};
use ruvid::config::RuvidConfig;
use ruvid::domain::SourceKind;
use ruvid::domain::download_job::DownloadJob;
use ruvid::downloader::engine::{CancellationToken, execute_download_with_control};
use ruvid::resolver::registry::ResolverRegistry;
use ruvid::resolver::registry::fetch_playlist_entries;
use ruvid::resolver::{ResolveContext, validate_url_security};
use ruvid::storage::sanitize_filename;
use ruvid::telemetry::{ProgressCallback, StageCallback, redact_stage_detail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
const DEFAULT_JOBS: usize = 4;
const MIN_JOBS: usize = 1;
const MAX_JOBS: usize = 16;

fn advance_monotonic_percent(max_percent: &AtomicU64, candidate: u64) -> u64 {
    max_percent
        .fetch_max(candidate, Ordering::Relaxed)
        .max(candidate)
}

fn smooth_unknown_total_percent(downloaded: u64) -> u64 {
    if downloaded == 0 {
        12
    } else {
        let mb = downloaded as f64 / 1_048_576.0;
        let delta = ((1.0 - (-mb / 12.0).exp()) * 63.0).floor() as u64;
        (12 + delta).min(75)
    }
}

struct NativeProgressSink<W> {
    out: Arc<Mutex<W>>,
    job_id: String,
    total_duration_us: Option<u64>,
    label: &'static str,
    max_percent: Arc<AtomicU64>,
    terminal_emitted: Arc<AtomicBool>,
}

impl<W: Write + Send + 'static> ProgressSink for NativeProgressSink<W> {
    fn on_progress(&self, update: ProgressUpdate) {
        let elapsed_us = update.out_time_us.unwrap_or(0);
        let total_us = self.total_duration_us.unwrap_or(0);
        let raw_percent = if update.finished {
            98
        } else if total_us > 0 {
            (88 + ((elapsed_us.min(total_us) as f64 / total_us as f64) * 10.0).floor() as u64)
                .min(97)
        } else {
            (89 + (elapsed_us / 5_000_000).min(7)).min(96)
        };
        let percent = advance_monotonic_percent(&self.max_percent, raw_percent);
        let status = if total_us > 0 {
            format!(
                "{}: {} / {}",
                self.label,
                format_media_time(elapsed_us),
                format_media_time(total_us)
            )
        } else if elapsed_us > 0 {
            format!("{}: {}", self.label, format_media_time(elapsed_us))
        } else {
            format!("{}...", self.label)
        };
        send_non_terminal_message(
            &self.out,
            &self.terminal_emitted,
            &json!({
                "jobId": self.job_id,
                "percent": percent,
                "status": status,
                "speed": update.speed.clone().unwrap_or_default(),
                "stage": "ruvic_convert",
                "stageDetail": status,
                "stageTimestamp": format_utc_timestamp()
            }),
        );
    }
}

fn format_media_time(microseconds: u64) -> String {
    let seconds = microseconds / 1_000_000;
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

#[derive(Debug, Clone, Deserialize)]
struct ClipSpec {
    #[serde(rename = "startSec")]
    start_sec: f64,
    #[serde(rename = "endSec")]
    end_sec: f64,
    #[serde(default, rename = "chapterTitle")]
    chapter_title: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct IncomingMessage {
    #[serde(default)]
    action: String,
    #[serde(default, rename = "jobId")]
    job_id: String,
    #[serde(default, rename = "type")]
    media_type: String,
    #[serde(default)]
    quality: String,
    #[serde(default)]
    url: String,
    #[serde(default, rename = "filePath")]
    file_path: String,
    #[serde(default)]
    jobs: Option<usize>,
    #[serde(default)]
    clip: Option<ClipSpec>,
    #[serde(default)]
    channel: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    version: String,
    #[serde(default, rename = "audioLang")]
    audio_lang: String,
    #[serde(default)]
    referer: String,
    #[serde(default)]
    origin: String,
    #[serde(default, rename = "userAgent")]
    user_agent: String,
    #[serde(default)]
    cookie: String,
    #[serde(default, rename = "directVideoUrl")]
    direct_video_url: String,
    #[serde(default, rename = "directAudioUrl")]
    direct_audio_url: String,
    #[serde(default, rename = "suggestedFilename")]
    suggested_filename: String,
    #[serde(default, rename = "sourceKind")]
    source_kind: String,
}

#[derive(Debug, Clone)]
struct ActiveJobEntry {
    cancel: CancellationToken,
    terminal_emitted: Arc<AtomicBool>,
}

type ActiveJobs = Arc<Mutex<HashMap<String, ActiveJobEntry>>>;

#[derive(Debug, Clone)]
struct HostRuntimeConfig {
    download_dir: PathBuf,
    staging_dir: PathBuf,
    allow_private_net: bool,
    allow_local_test_url: bool,
}

impl Default for HostRuntimeConfig {
    fn default() -> Self {
        Self {
            download_dir: download_root(),
            staging_dir: staging_root(),
            allow_private_net: false,
            allow_local_test_url: false,
        }
    }
}

impl HostRuntimeConfig {
    fn from_env() -> Self {
        let mut cfg = Self::default();
        if std::env::var("RUVI_NATIVE_HOST_ALLOW_LOCAL").as_deref() == Ok("1") {
            cfg.allow_local_test_url = true;
            cfg.allow_private_net = true;
        }
        if let Ok(val) = std::env::var("RUVI_NATIVE_HOST_DOWNLOAD_DIR") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                cfg.download_dir = PathBuf::from(trimmed);
            }
        }
        if let Ok(val) = std::env::var("RUVI_NATIVE_HOST_STAGING_DIR") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                cfg.staging_dir = PathBuf::from(trimmed);
            }
        }
        cfg
    }
}

fn resolve_jobs(jobs: Option<usize>) -> usize {
    jobs.unwrap_or(DEFAULT_JOBS).clamp(MIN_JOBS, MAX_JOBS)
}

fn log_path() -> PathBuf {
    let local = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    local.join("RuviTube").join("nativehost.log")
}

fn format_utc_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hh = rem / 3_600;
    let mm = (rem % 3_600) / 60;
    let ss = rem % 60;

    // Howard Hinnant's civil-from-days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

fn redact_query_secrets(text: &str) -> String {
    redact_stage_detail(text)
}

fn log_event(event: &str) {
    let path = log_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.len() > MAX_LOG_BYTES
    {
        let _ = std::fs::write(&path, b"");
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let line = format!(
            "{} {}\n",
            format_utc_timestamp(),
            redact_query_secrets(event)
        );
        let _ = f.write_all(line.as_bytes());
    }
}

fn write_native_frame<W: Write>(writer: &mut W, value: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let len = u32::try_from(bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame exceeds u32::MAX"))?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()
}

fn read_native_frame<R: Read>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; 4];
    match reader.read_exact(&mut header) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(header) as usize;
    if len == 0 || len > MAX_MESSAGE_BYTES {
        return Ok(None);
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    Ok(Some(buf))
}

fn send_native_message<W: Write>(writer_lock: &Arc<Mutex<W>>, value: &Value) {
    if let Ok(mut out) = writer_lock.lock() {
        let _ = write_native_frame(&mut *out, value);
    }
}

fn send_non_terminal_message<W: Write>(
    writer_lock: &Arc<Mutex<W>>,
    terminal_emitted: &AtomicBool,
    value: &Value,
) {
    if let Ok(mut out) = writer_lock.lock() {
        if !terminal_emitted.load(Ordering::SeqCst) {
            let _ = write_native_frame(&mut *out, value);
        }
    }
}

fn emit_terminal_once<W: Write>(
    writer_lock: &Arc<Mutex<W>>,
    terminal_emitted: &AtomicBool,
    value: &Value,
) -> bool {
    if let Ok(mut out) = writer_lock.lock()
        && terminal_emitted
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    {
        let _ = write_native_frame(&mut *out, value);
        return true;
    }
    false
}

fn download_root() -> PathBuf {
    let profile = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    profile.join("Downloads").join("RuviTube")
}

fn legacy_download_root() -> PathBuf {
    let profile = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    profile.join("Downloads").join("GeTube")
}

fn staging_root() -> PathBuf {
    let local = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    local.join("RuviTube").join("staging")
}

fn is_allowed_youtube_url(url: &str) -> bool {
    if url.is_empty() || url.len() > 2048 {
        return false;
    }
    let without_frag = url.split('#').next().unwrap_or(url);
    let allowed_prefixes = [
        "https://www.youtube.com/playlist?",
        "https://m.youtube.com/playlist?",
        "https://music.youtube.com/playlist?",
        "https://www.youtube.com/watch?",
        "https://m.youtube.com/watch?",
        "https://music.youtube.com/watch?",
        "https://www.youtube.com/shorts/",
        "https://m.youtube.com/shorts/",
        "https://www.youtube.com/live/",
        "https://www.youtube.com/embed/",
        "https://youtu.be/",
    ];
    let Some(rest) = allowed_prefixes
        .iter()
        .find_map(|pfx| without_frag.strip_prefix(pfx))
    else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    rest.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '_' | '-' | '=' | '&' | '%' | '.' | ':' | '+' | '/' | '?')
    })
}

fn url_validation_ctx() -> Option<&'static ResolveContext> {
    static CTX: OnceLock<Option<ResolveContext>> = OnceLock::new();
    CTX.get_or_init(|| ResolveContext::build("RuviTools/2.2", 4, 5, None, &[], true, 0).ok())
        .as_ref()
}

fn is_allowed_request_url(url: &str, allow_local_test_url: bool) -> bool {
    if url.is_empty()
        || url.len() > 8192
        || url
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return false;
    }
    let has_http_scheme = url
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || url
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"));
    if !has_http_scheme {
        return false;
    }
    let Some(ctx) = url_validation_ctx() else {
        return is_allowed_youtube_url(url);
    };
    let Ok(parsed) = ctx.validate_url(url) else {
        return false;
    };
    validate_url_security(&parsed, allow_local_test_url).is_ok()
}

fn sanitize_header_value(raw: &str, max_len: usize) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > max_len
        || trimmed.bytes().any(|b| b.is_ascii_control())
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn sanitize_http_header_url(raw: &str, allow_local_test_url: bool) -> Option<String> {
    let val = sanitize_header_value(raw, 4096)?;
    if is_allowed_request_url(&val, allow_local_test_url) {
        Some(val)
    } else {
        None
    }
}

fn build_forward_headers(
    msg: &IncomingMessage,
    allow_local_test_url: bool,
) -> (Vec<(String, String)>, Option<String>) {
    if is_allowed_youtube_url(&msg.url) || msg.source_kind.eq_ignore_ascii_case("youtube") {
        return (Vec::new(), None);
    }
    let mut headers = Vec::new();
    if let Some(referer) = sanitize_http_header_url(&msg.referer, allow_local_test_url) {
        headers.push(("Referer".to_string(), referer));
    }
    if let Some(origin) = sanitize_http_header_url(&msg.origin, allow_local_test_url) {
        headers.push(("Origin".to_string(), origin));
    }
    let ua = sanitize_header_value(&msg.user_agent, 1024);
    if let Some(ref ua_val) = ua {
        headers.push(("User-Agent".to_string(), ua_val.clone()));
    }
    let is_https = msg
        .url
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"));
    if (is_https || allow_local_test_url)
        && let Some(cookie_val) = sanitize_header_value(&msg.cookie, 16_384)
    {
        headers.push(("Cookie".to_string(), cookie_val));
    }
    (headers, ua)
}

fn is_allowed_direct_stream_url(url: &str, allow_local_test_url: bool) -> bool {
    if !is_allowed_request_url(url, allow_local_test_url) {
        return false;
    }
    let Some(after_scheme) = url
        .strip_prefix("https://")
        .or_else(|| allow_local_test_url.then(|| url.strip_prefix("http://")).flatten())
    else {
        return false;
    };
    let authority = after_scheme.split('/').next().unwrap_or("");
    let host = authority
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if url.starts_with("https://") && (host.ends_with(".googlevideo.com") || host == "googlevideo.com")
    {
        return true;
    }
    allow_local_test_url && (host == "127.0.0.1" || host == "localhost")
}

fn build_youtube_direct_headers(msg: &IncomingMessage) -> Vec<(String, String)> {
    let mut headers = vec![
        ("Origin".to_string(), "https://www.youtube.com".to_string()),
        (
            "Referer".to_string(),
            "https://www.youtube.com/".to_string(),
        ),
    ];
    if let Some(ua) = sanitize_header_value(&msg.user_agent, 1024) {
        headers.push(("User-Agent".to_string(), ua));
    }
    if let Some(cookie) = sanitize_header_value(&msg.cookie, 16_384) {
        headers.push(("Cookie".to_string(), cookie));
    }
    headers
}

fn resolve_effective_title(
    outcome_title: &str,
    suggested_filename: &str,
    msg_title: &str,
    url: &str,
) -> String {
    let is_generic = |s: &str| {
        s.is_empty() || s.eq_ignore_ascii_case("youtube_video") || s.eq_ignore_ascii_case("media")
    };
    let out_trimmed = outcome_title.trim();
    if !is_generic(out_trimmed) {
        return out_trimmed.to_string();
    }
    let sf_trimmed = suggested_filename.trim();
    if !sf_trimmed.is_empty() {
        let stem = Path::new(sf_trimmed)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(sf_trimmed);
        if !stem.is_empty() {
            return stem.to_string();
        }
    }
    let msg_trimmed = msg_title.trim();
    if !msg_trimmed.is_empty() {
        return msg_trimmed.to_string();
    }
    let path_part = url
        .split('#')
        .next()
        .unwrap_or(url)
        .split('?')
        .next()
        .unwrap_or(url);
    if let Some(last_seg) = path_part.rsplit('/').find(|s| !s.is_empty()) {
        let stem = Path::new(last_seg)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(last_seg)
            .trim();
        if !stem.is_empty() {
            return stem.to_string();
        }
    }
    "RuviTube_Media".to_string()
}

fn is_valid_job_id(job_id: &str) -> bool {
    !job_id.is_empty()
        && job_id.len() <= 64
        && job_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn validate_clip(clip: &ClipSpec) -> Result<(), &'static str> {
    if !clip.start_sec.is_finite() || !clip.end_sec.is_finite() {
        return Err("Kesit zamanı geçersiz.");
    }
    if clip.start_sec < 0.0 || clip.end_sec <= clip.start_sec {
        return Err("Kesit bitişi başlangıçtan sonra olmalı.");
    }
    Ok(())
}

fn file_stamp(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    format!("{h:02}-{m:02}-{s:02}")
}

fn normalize_mp3_bitrate_arg(quality: &str) -> String {
    let lower = quality.trim().to_ascii_lowercase();
    if lower == "vbr" || lower == "mp3:0" || lower == "0" {
        return "vbr".to_string();
    }
    if lower.starts_with("320") {
        "320k".to_string()
    } else if lower.starts_with("256") {
        "256k".to_string()
    } else if lower.starts_with("128") {
        "128k".to_string()
    } else {
        "192k".to_string()
    }
}

fn quality_tag(media_type: &str, quality: &str) -> String {
    if media_type.eq_ignore_ascii_case("MP3") {
        let lower = quality.trim().to_ascii_lowercase();
        if lower == "vbr" || lower == "mp3:0" {
            "VBR".to_string()
        } else if lower.starts_with("320") {
            "320kbps".to_string()
        } else if lower.starts_with("256") {
            "256kbps".to_string()
        } else if lower.starts_with("128") {
            "128kbps".to_string()
        } else {
            "192kbps".to_string()
        }
    } else if media_type.eq_ignore_ascii_case("M4A") {
        "M4A".to_string()
    } else if media_type.eq_ignore_ascii_case("OPUS")
        || media_type.eq_ignore_ascii_case("WEBM-AUDIO")
    {
        "Opus".to_string()
    } else if media_type.eq_ignore_ascii_case("WAV") {
        "WAV".to_string()
    } else if media_type.eq_ignore_ascii_case("AAC") {
        "AAC".to_string()
    } else if quality.is_empty() || quality == "best" {
        "En iyi".to_string()
    } else if quality.eq_ignore_ascii_case("h264") || quality.eq_ignore_ascii_case("mp4-h264") {
        "H264-MP4".to_string()
    } else if let Some((_itag, fb)) = quality.split_once('|') {
        fb.split(':').next().unwrap_or(fb).to_string()
    } else {
        quality.to_string()
    }
}

fn resolve_video_format_spec(quality: &str) -> String {
    let q = quality.trim();
    if q.is_empty() || q.eq_ignore_ascii_case("best") {
        return "best".to_string();
    }
    let lower = q.to_ascii_lowercase();
    if lower == "h264" || lower == "mp4-h264" {
        return "h264".to_string();
    }
    if is_valid_resolution_spec(&lower) {
        return lower;
    }
    if is_valid_itag_spec(&lower) {
        return lower;
    }
    // Composite `itag-<id>|<height>p[60][:mp4|webm]`
    if let Some((primary, fallback)) = lower.split_once('|') {
        let (res, cont) = match fallback.split_once(':') {
            Some((r, c)) => (r, Some(c)),
            None => (fallback, None),
        };
        let cont_ok = cont.is_none_or(|c| c == "mp4" || c == "webm");
        if is_valid_itag_spec(primary) && is_valid_resolution_spec(res) && cont_ok {
            return lower;
        }
    }
    "best".to_string()
}

fn is_valid_resolution_spec(s: &str) -> bool {
    let base = s.strip_suffix("60").unwrap_or(s);
    matches!(
        base,
        "4320p" | "2160p" | "1440p" | "1080p" | "720p" | "480p" | "360p" | "240p" | "144p"
    )
}

fn is_valid_itag_spec(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("itag-") else {
        return false;
    };
    let mut parts = rest.splitn(2, '-');
    let num = parts.next().unwrap_or("");
    let suffix_ok = parts
        .next()
        .is_none_or(|sfx| !sfx.is_empty() && sfx.chars().all(|c| c.is_ascii_alphanumeric()));
    !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) && suffix_ok
}

async fn fetch_youtube_thumbnail_bytes(raw_url: &str, allow_private_net: bool) -> Option<Vec<u8>> {
    let parsed = ruvid::resolver::validate_url_security(
        &ruvid::resolver::ResolveContext::build(
            "RuviTools/2.1",
            4,
            5,
            None,
            &[],
            allow_private_net,
            1,
        )
        .ok()?
        .validate_url(raw_url)
        .ok()?,
        allow_private_net,
    )
    .ok()
    .and_then(|()| {
        ruvid::resolver::ResolveContext::build(
            "RuviTools/2.1",
            4,
            5,
            None,
            &[],
            allow_private_net,
            1,
        )
        .ok()
    })?;
    let u = parsed.validate_url(raw_url).ok()?;
    if !ruvid::resolver::platform::youtube::is_youtube_url(&u) {
        return None;
    }
    let host = u.host_str().unwrap_or("");
    if host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1" {
        return None;
    }
    let vid = ruvid::resolver::platform::youtube::extract_video_id(&u)?;
    let thumb_url = format!("https://i.ytimg.com/vi/{vid}/hqdefault.jpg");
    let resp = parsed.client.get(&thumb_url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    if bytes.len() >= 64 && bytes.len() <= 2 * 1024 * 1024 {
        Some(bytes.to_vec())
    } else {
        None
    }
}

fn validate_download_path(path_str: &str) -> Result<PathBuf, String> {
    if path_str.trim().is_empty() {
        return Err("Dosya yolu boş.".to_string());
    }
    let root_new = download_root();
    let root_old = legacy_download_root();
    let root_env = HostRuntimeConfig::from_env().download_dir;
    let _ = std::fs::create_dir_all(&root_new);
    let canon_new = std::fs::canonicalize(&root_new).unwrap_or(root_new);
    let canon_old = std::fs::canonicalize(&root_old).unwrap_or(root_old);
    let canon_env = std::fs::canonicalize(&root_env).unwrap_or(root_env);
    let canon_target =
        std::fs::canonicalize(path_str).map_err(|_| "İndirilen dosya bulunamadı.".to_string())?;
    if !canon_target.starts_with(&canon_new)
        && !canon_target.starts_with(&canon_old)
        && !canon_target.starts_with(&canon_env)
    {
        return Err("Yalnızca RuviTube indirme klasöründeki dosyalar açılabilir.".to_string());
    }
    Ok(canon_target)
}

async fn handle_probe_job<W: Write>(
    msg: IncomingMessage,
    out: Arc<Mutex<W>>,
    cfg: HostRuntimeConfig,
) {
    let job_id = msg.job_id.clone();
    if !is_valid_job_id(&job_id) || !is_allowed_request_url(&msg.url, cfg.allow_local_test_url) {
        send_native_message(
            &out,
            &json!({
                "jobId": job_id,
                "action": "probe_result",
                "done": true,
                "ok": false,
                "error": "Geçersiz veya güvenlik politikasına aykırı medya adresi."
            }),
        );
        return;
    }

    log_event(&format!(
        "PROBE_START jobId={job_id} url={}",
        redact_query_secrets(&msg.url)
    ));
    let ruvid_cfg = RuvidConfig::default();
    let (forward_headers, ua_override) = build_forward_headers(&msg, cfg.allow_local_test_url);
    let effective_ua = ua_override
        .as_deref()
        .unwrap_or(&ruvid_cfg.network.user_agent);
    let ctx = match ResolveContext::build(
        effective_ua,
        ruvid_cfg.network.connect_timeout_seconds,
        20,
        None,
        &forward_headers,
        cfg.allow_private_net,
        2,
    ) {
        Ok(c) => c,
        Err(e) => {
            log_event(&format!("PROBE_ERR jobId={job_id} err={e}"));
            let err_redacted = redact_query_secrets(&e.to_string());
            send_native_message(
                &out,
                &json!({
                    "jobId": job_id,
                    "action": "probe_result",
                    "done": true,
                    "ok": false,
                    "error": err_redacted
                }),
            );
            return;
        }
    };

    match ResolverRegistry::resolve(&ctx, &msg.url).await {
        Ok(source) => {
            let source_kind = if is_allowed_youtube_url(&msg.url) {
                "youtube"
            } else {
                match source.kind {
                    SourceKind::HlsVod => "hls",
                    SourceKind::DashVod => "dash",
                    SourceKind::DirectHttp | SourceKind::PlatformHtml => "direct",
                }
            };
            let streams: Vec<Value> = source
                .streams
                .iter()
                .map(|s| {
                    let total_bytes = match &s.payload {
                        ruvid::domain::stream::StreamPayload::DirectHttp {
                            total_bytes, ..
                        } => *total_bytes,
                        _ => None,
                    };
                    json!({
                        "id": s.id,
                        "kind": format!("{:?}", s.kind).to_ascii_lowercase(),
                        "container": s.container,
                        "width": s.width,
                        "height": s.height,
                        "fps": s.frame_rate,
                        "codecs": s.codecs,
                        "bandwidth_bps": s.bandwidth_bps,
                        "total_bytes": total_bytes,
                        "language": s.language,
                    })
                })
                .collect();
            let chapters: Vec<Value> = source
                .chapters
                .iter()
                .map(|c| {
                    json!({
                        "title": c.title,
                        "startSec": c.start_seconds,
                        "endSec": c.end_seconds,
                    })
                })
                .collect();
            let subtitles: Vec<Value> = source
                .subtitles
                .iter()
                .map(|sub| {
                    json!({
                        "language": sub.language,
                        "name": sub.name,
                        "url": redact_query_secrets(&sub.url),
                        "format": sub.format,
                        "isAuto": sub.is_auto,
                    })
                })
                .collect();
            log_event(&format!(
                "PROBE_OK jobId={job_id} kind={source_kind} streams={} chapters={} subtitles={}",
                streams.len(),
                chapters.len(),
                subtitles.len()
            ));
            send_native_message(
                &out,
                &json!({
                    "jobId": job_id,
                    "action": "probe_result",
                    "done": true,
                    "ok": true,
                    "title": source.title,
                    "sourceKind": source_kind,
                    "defaultExt": source.default_ext,
                    "streams": streams,
                    "chapters": chapters,
                    "subtitles": subtitles
                }),
            );
        }
        Err(e) => {
            log_event(&format!("PROBE_ERR jobId={job_id} err={e}"));
            let err_redacted = redact_query_secrets(&e.to_string());
            send_native_message(
                &out,
                &json!({
                    "jobId": job_id,
                    "action": "probe_result",
                    "done": true,
                    "ok": false,
                    "error": err_redacted
                }),
            );
        }
    }
}

async fn handle_playlist_job<W: Write>(msg: IncomingMessage, out: Arc<Mutex<W>>) {
    let job_id = msg.job_id.clone();
    let valid_playlist = is_allowed_youtube_url(&msg.url) && has_playlist_id(&msg.url);
    if !is_valid_job_id(&job_id) || !valid_playlist {
        send_native_message(
            &out,
            &json!({"jobId":job_id,"action":"playlist_result","done":true,"ok":false,"error":"Geçerli bir YouTube oynatma listesi adresi gerekli."}),
        );
        return;
    }
    let cfg = RuvidConfig::default();
    let ctx = match ResolveContext::build(
        &cfg.network.user_agent,
        cfg.network.connect_timeout_seconds,
        20,
        None,
        &[],
        false,
        2,
    ) {
        Ok(ctx) => ctx,
        Err(error) => {
            let err_redacted = redact_query_secrets(&error.to_string());
            send_native_message(
                &out,
                &json!({"jobId":job_id,"action":"playlist_result","done":true,"ok":false,"error":err_redacted}),
            );
            return;
        }
    };
    match fetch_playlist_entries(&ctx, &msg.url).await {
        Ok(entries) => {
            let entries: Vec<Value> = entries
                .into_iter()
                .take(100)
                .map(|entry| {
                    json!({
                        "index": entry.index,
                        "title": entry.title.unwrap_or_default(),
                        "url": entry.url
                    })
                })
                .collect();
            send_native_message(
                &out,
                &json!({"jobId":job_id,"action":"playlist_result","done":true,"ok":true,"entries":entries}),
            );
        }
        Err(error) => {
            let err_redacted = redact_query_secrets(&error.to_string());
            send_native_message(
                &out,
                &json!({"jobId":job_id,"action":"playlist_result","done":true,"ok":false,"error":err_redacted}),
            );
        }
    }
}

fn has_playlist_id(url: &str) -> bool {
    url.split_once('?')
        .map(|(_, query)| {
            query.split('&').any(|part| {
                part.strip_prefix("list=").is_some_and(|id| {
                    !id.is_empty()
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                })
            })
        })
        .unwrap_or(false)
}

fn register_or_get_active_job(active_jobs: &ActiveJobs, job_id: &str) -> ActiveJobEntry {
    if let Ok(mut map) = active_jobs.lock() {
        map.entry(job_id.to_string())
            .or_insert_with(|| ActiveJobEntry {
                cancel: CancellationToken::new(),
                terminal_emitted: Arc::new(AtomicBool::new(false)),
            })
            .clone()
    } else {
        ActiveJobEntry {
            cancel: CancellationToken::new(),
            terminal_emitted: Arc::new(AtomicBool::new(false)),
        }
    }
}

fn handle_cancel_message<W: Write>(
    job_id: &str,
    active_jobs: &ActiveJobs,
    out: &Arc<Mutex<W>>,
) -> bool {
    let entry = active_jobs
        .lock()
        .ok()
        .and_then(|map| map.get(job_id).cloned());
    if let Some(entry) = entry {
        entry.cancel.cancel();
        let _ = emit_terminal_once(
            out,
            &entry.terminal_emitted,
            &json!({
                "jobId": job_id,
                "percent": 0,
                "done": true,
                "ok": false,
                "status": "İptal edildi",
                "error": "Kullanıcı iptal etti.",
                "stage": "cancelled",
                "stageDetail": "Kullanıcı iptal etti.",
                "stageTimestamp": format_utc_timestamp(),
                "hostVersion": env!("CARGO_PKG_VERSION")
            }),
        );
        log_event(&format!("DOWNLOAD_CANCELLED jobId={job_id}"));
        true
    } else {
        false
    }
}

struct JobSuccess {
    file_name: String,
    final_dest: PathBuf,
    file_size: u64,
}

struct JobFailure {
    status: String,
    error: String,
    stage: &'static str,
    partial_dest: Option<PathBuf>,
}

fn infer_subtitle_ext(content_type: Option<&str>, url: &str, fallback_fmt: &str) -> String {
    if let Some(ct) = content_type {
        let lower = ct
            .split(';')
            .next()
            .unwrap_or(ct)
            .trim()
            .to_ascii_lowercase();
        if lower == "text/vtt" {
            return "vtt".to_string();
        }
        if lower == "application/x-subrip" || lower == "text/srt" {
            return "srt".to_string();
        }
        if lower == "text/x-sbv" {
            return "sbv".to_string();
        }
    }
    let path_part = url
        .split('#')
        .next()
        .unwrap_or(url)
        .split('?')
        .next()
        .unwrap_or(url);
    if let Some(ext) = Path::new(path_part)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        && matches!(ext.as_str(), "vtt" | "srt" | "sbv")
    {
        return ext;
    }
    let fb = fallback_fmt.trim().to_ascii_lowercase();
    if matches!(fb.as_str(), "vtt" | "srt" | "sbv") {
        fb
    } else {
        "vtt".to_string()
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_subtitle_pipeline<W: Write + Send + 'static>(
    msg: &IncomingMessage,
    cfg: &HostRuntimeConfig,
    out: &Arc<Mutex<W>>,
    terminal_emitted: &Arc<AtomicBool>,
    cancel: &CancellationToken,
    job_staging: &Path,
    final_dir: &Path,
    final_tag: &str,
    jobs: usize,
) -> Result<JobSuccess, JobFailure> {
    let fail = |status: &str, err: String, partial_dest: Option<PathBuf>| JobFailure {
        status: status.to_string(),
        error: redact_query_secrets(&err),
        stage: "error",
        partial_dest,
    };

    let ruvid_cfg = RuvidConfig::default();
    let (forward_headers, ua_override) = build_forward_headers(msg, cfg.allow_local_test_url);
    let effective_ua = ua_override
        .as_deref()
        .unwrap_or(&ruvid_cfg.network.user_agent);
    let ctx = ResolveContext::build(
        effective_ua,
        ruvid_cfg.network.connect_timeout_seconds,
        20,
        None,
        &forward_headers,
        cfg.allow_private_net,
        2,
    )
    .map_err(|e| fail("Altyazı hatası", e.to_string(), None))?;

    let is_yt_like =
        is_allowed_youtube_url(&msg.url) || msg.source_kind.eq_ignore_ascii_case("youtube");

    let (sub_url, resolved_title, fallback_fmt) = if is_yt_like {
        let source = tokio::select! {
            _ = cancel.cancelled() => {
                return Err(JobFailure {
                    status: "İptal edildi".to_string(),
                    error: "Kullanıcı iptal etti.".to_string(),
                    stage: "cancelled",
                    partial_dest: None,
                });
            }
            res = ResolverRegistry::resolve(&ctx, &msg.url) => {
                res.map_err(|e| fail("Altyazı çözümleme hatası", e.to_string(), None))?
            }
        };
        let requested_lang = msg.audio_lang.trim();
        let chosen = if !requested_lang.is_empty() {
            source
                .subtitles
                .iter()
                .find(|t| {
                    !t.is_auto
                        && (t.language.eq_ignore_ascii_case(requested_lang)
                            || t.language
                                .to_ascii_lowercase()
                                .starts_with(&format!("{}-", requested_lang.to_ascii_lowercase())))
                })
                .or_else(|| {
                    source.subtitles.iter().find(|t| {
                        t.language.eq_ignore_ascii_case(requested_lang)
                            || t.language
                                .to_ascii_lowercase()
                                .starts_with(&format!("{}-", requested_lang.to_ascii_lowercase()))
                    })
                })
        } else {
            source
                .subtitles
                .iter()
                .find(|t| !t.is_auto && (t.format == "vtt" || t.format == "srt"))
                .or_else(|| {
                    source
                        .subtitles
                        .iter()
                        .find(|t| t.format == "vtt" || t.format == "srt")
                })
                .or_else(|| source.subtitles.first())
        };
        let Some(track) = chosen else {
            return Err(fail(
                "Altyazı bulunamadı",
                "Bu video için indirilebilir altyazı bulunamadı.".to_string(),
                None,
            ));
        };
        (track.url.clone(), source.title, track.format.clone())
    } else {
        (msg.url.clone(), String::new(), "vtt".to_string())
    };

    send_non_terminal_message(
        out,
        terminal_emitted,
        &json!({
            "jobId": msg.job_id,
            "percent": 40,
            "jobs": jobs,
            "status": "Altyazı indiriliyor...",
            "stage": "download",
            "stageDetail": "Downloading subtitle payload",
            "stageTimestamp": format_utc_timestamp()
        }),
    );

    let resp = tokio::select! {
        _ = cancel.cancelled() => {
            return Err(JobFailure {
                status: "İptal edildi".to_string(),
                error: "Kullanıcı iptal etti.".to_string(),
                stage: "cancelled",
                partial_dest: None,
            });
        }
        res = ctx.client.get(&sub_url).send() => {
            res.map_err(|e| fail("Altyazı indirme hatası", e.to_string(), None))?
        }
    };

    if !resp.status().is_success() {
        return Err(fail(
            "Altyazı indirme hatası",
            format!("HTTP {} downloading subtitle", resp.status().as_u16()),
            None,
        ));
    }

    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let sub_ext = infer_subtitle_ext(content_type.as_deref(), &sub_url, &fallback_fmt);

    let bytes = tokio::select! {
        _ = cancel.cancelled() => {
            return Err(JobFailure {
                status: "İptal edildi".to_string(),
                error: "Kullanıcı iptal etti.".to_string(),
                stage: "cancelled",
                partial_dest: None,
            });
        }
        res = resp.bytes() => {
            res.map_err(|e| fail("Altyazı indirme hatası", e.to_string(), None))?
        }
    };
    if bytes.len() > 16 * 1024 * 1024 {
        return Err(fail(
            "Altyazı indirme hatası",
            "Altyazı dosyası izin verilen boyutu (16 MB) aşıyor.".to_string(),
            None,
        ));
    }

    let effective_title = resolve_effective_title(
        &resolved_title,
        &msg.suggested_filename,
        &msg.title,
        &msg.url,
    );
    let mut clean_title = sanitize_filename(&effective_title);
    if clean_title.chars().count() > 100 {
        clean_title = clean_title.chars().take(100).collect();
    }
    if clean_title.is_empty() {
        clean_title = "RuviTube_Subtitle".to_string();
    }

    let final_file_name = format!("{clean_title} [{final_tag}].{sub_ext}");
    let staged_file = job_staging.join(&final_file_name);
    {
        let mut f = std::fs::File::create(&staged_file)
            .map_err(|e| fail("Dosya yazma hatası", e.to_string(), None))?;
        f.write_all(&bytes)
            .map_err(|e| fail("Dosya yazma hatası", e.to_string(), None))?;
        let _ = f.flush();
    }

    let final_dest = final_dir.join(&final_file_name);
    if final_dest.exists() {
        let _ = std::fs::remove_file(&final_dest);
    }
    if std::fs::rename(&staged_file, &final_dest).is_err() {
        std::fs::copy(&staged_file, &final_dest).map_err(|e| {
            fail(
                "Dosya taşıma hatası",
                e.to_string(),
                Some(final_dest.clone()),
            )
        })?;
        let _ = std::fs::remove_file(&staged_file);
    }

    let file_size = std::fs::metadata(&final_dest).map(|m| m.len()).unwrap_or(0);
    Ok(JobSuccess {
        file_name: final_file_name,
        final_dest,
        file_size,
    })
}

#[cfg(test)]
async fn handle_download_job_with_config<W: Write + Send + 'static>(
    msg: IncomingMessage,
    out: Arc<Mutex<W>>,
    cfg: HostRuntimeConfig,
) {
    let active_jobs: ActiveJobs = Arc::new(Mutex::new(HashMap::new()));
    let entry = if is_valid_job_id(&msg.job_id) {
        Some(register_or_get_active_job(&active_jobs, &msg.job_id))
    } else {
        None
    };
    handle_download_job_controlled(msg, out, cfg, active_jobs, entry).await;
}

async fn handle_download_job_controlled<W: Write + Send + 'static>(
    msg: IncomingMessage,
    out: Arc<Mutex<W>>,
    cfg: HostRuntimeConfig,
    active_jobs: ActiveJobs,
    pre_entry: Option<ActiveJobEntry>,
) {
    let job_id = msg.job_id.clone();
    if !is_valid_job_id(&job_id) {
        send_native_message(
            &out,
            &json!({
                "jobId": job_id,
                "percent": 0,
                "done": true,
                "ok": false,
                "status": "İşlem başarısız",
                "error": "Geçersiz iş kimliği."
            }),
        );
        return;
    }

    let entry = pre_entry.unwrap_or_else(|| register_or_get_active_job(&active_jobs, &job_id));

    if !is_allowed_request_url(&msg.url, cfg.allow_local_test_url) {
        if let Ok(mut map) = active_jobs.lock() {
            map.remove(&job_id);
        }
        let _ = emit_terminal_once(
            &out,
            &entry.terminal_emitted,
            &json!({
                "jobId": job_id,
                "percent": 0,
                "done": true,
                "ok": false,
                "status": "İşlem başarısız",
                "error": "Geçersiz veya güvenlik politikasına aykırı medya adresi."
            }),
        );
        return;
    }

    if let Some(ref c) = msg.clip
        && let Err(err_msg) = validate_clip(c)
    {
        if let Ok(mut map) = active_jobs.lock() {
            map.remove(&job_id);
        }
        let _ = emit_terminal_once(
            &out,
            &entry.terminal_emitted,
            &json!({
                "jobId": job_id,
                "percent": 0,
                "done": true,
                "ok": false,
                "status": "İşlem başarısız",
                "error": err_msg
            }),
        );
        return;
    }

    let jobs = resolve_jobs(msg.jobs);
    log_event(&format!(
        "DOWNLOAD_START jobId={job_id} type={} quality={} jobs={jobs} clip={:?}",
        msg.media_type,
        msg.quality,
        msg.clip.as_ref().map(|c| (c.start_sec, c.end_sec))
    ));

    let max_percent = Arc::new(AtomicU64::new(10));
    let initial_status = format!("ruvid saf Rust motoru bağlanıyor (Hız x{jobs})...");
    send_non_terminal_message(
        &out,
        &entry.terminal_emitted,
        &json!({
            "jobId": job_id,
            "percent": 10,
            "jobs": jobs,
            "status": initial_status,
            "stage": "resolve",
            "stageDetail": initial_status,
            "stageTimestamp": format_utc_timestamp()
        }),
    );

    let job_staging = cfg.staging_dir.join(&job_id);
    let _ = std::fs::create_dir_all(&job_staging);
    let final_dir = cfg.download_dir.clone();
    let _ = std::fs::create_dir_all(&final_dir);

    let result = execute_download_pipeline(
        &msg,
        &cfg,
        &out,
        &entry,
        &max_percent,
        &job_staging,
        &final_dir,
        jobs,
    )
    .await;

    // All ruvid/ruvic/staging file handles have now dropped before removing staging dir.
    if let Err(ref failure) = result
        && let Some(ref partial) = failure.partial_dest
    {
        let _ = std::fs::remove_file(partial);
    }
    if entry.cancel.is_cancelled()
        && let Ok(ref ok_res) = result
    {
        let _ = std::fs::remove_file(&ok_res.final_dest);
    }

    let _ = std::fs::remove_dir_all(&job_staging);
    if let Ok(mut map) = active_jobs.lock() {
        map.remove(&job_id);
    }

    match result {
        Ok(ok_res) if !entry.cancel.is_cancelled() => {
            log_event(&format!(
                "DOWNLOAD_OK jobId={job_id} size={} file={}",
                ok_res.file_size,
                ok_res.final_dest.display()
            ));
            let done_pct = advance_monotonic_percent(&max_percent, 100);
            let _ = emit_terminal_once(
                &out,
                &entry.terminal_emitted,
                &json!({
                    "jobId": job_id,
                    "percent": done_pct,
                    "done": true,
                    "ok": true,
                    "jobs": jobs,
                    "status": "Tamamlandı",
                    "fileName": ok_res.file_name,
                    "filePath": ok_res.final_dest.to_string_lossy(),
                    "fileSize": ok_res.file_size,
                    "isClip": msg.clip.is_some(),
                    "stage": "done",
                    "stageDetail": ok_res.file_name,
                    "stageTimestamp": format_utc_timestamp(),
                    "hostVersion": env!("CARGO_PKG_VERSION")
                }),
            );
        }
        Ok(_) => {
            let _ = emit_terminal_once(
                &out,
                &entry.terminal_emitted,
                &json!({
                    "jobId": job_id,
                    "percent": 0,
                    "done": true,
                    "ok": false,
                    "status": "İptal edildi",
                    "error": "Kullanıcı iptal etti.",
                    "stage": "cancelled",
                    "stageDetail": "Kullanıcı iptal etti.",
                    "stageTimestamp": format_utc_timestamp(),
                    "hostVersion": env!("CARGO_PKG_VERSION")
                }),
            );
        }
        Err(failure) => {
            let is_cancelled = entry.cancel.is_cancelled() || failure.stage == "cancelled";
            let (status, error, stage) = if is_cancelled {
                (
                    "İptal edildi".to_string(),
                    "Kullanıcı iptal etti.".to_string(),
                    "cancelled",
                )
            } else {
                log_event(&format!(
                    "DOWNLOAD_FAILED jobId={job_id} stage={} err={}",
                    failure.stage, failure.error
                ));
                (failure.status, failure.error, failure.stage)
            };
            let _ = emit_terminal_once(
                &out,
                &entry.terminal_emitted,
                &json!({
                    "jobId": job_id,
                    "percent": 0,
                    "done": true,
                    "ok": false,
                    "status": status,
                    "error": error,
                    "stage": stage,
                    "stageDetail": error,
                    "stageTimestamp": format_utc_timestamp(),
                    "hostVersion": env!("CARGO_PKG_VERSION")
                }),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_download_pipeline<W: Write + Send + 'static>(
    msg: &IncomingMessage,
    cfg: &HostRuntimeConfig,
    out: &Arc<Mutex<W>>,
    entry: &ActiveJobEntry,
    max_percent: &Arc<AtomicU64>,
    job_staging: &Path,
    final_dir: &Path,
    jobs: usize,
) -> Result<JobSuccess, JobFailure> {
    let job_id = msg.job_id.as_str();
    let cancel = &entry.cancel;
    let terminal_emitted = &entry.terminal_emitted;

    let tag = quality_tag(&msg.media_type, &msg.quality);
    let final_tag = match msg.clip {
        Some(ref c) => {
            let base = format!(
                "clip {}--{}",
                file_stamp(c.start_sec),
                file_stamp(c.end_sec)
            );
            if let Some(ref chap) = c.chapter_title {
                let clean_chap: String = sanitize_filename(chap).chars().take(40).collect();
                if clean_chap.is_empty() {
                    base
                } else {
                    format!("{clean_chap} [{base}]")
                }
            } else {
                base
            }
        }
        None => tag,
    };

    if msg.media_type.eq_ignore_ascii_case("SUBTITLE") {
        return execute_subtitle_pipeline(
            msg,
            cfg,
            out,
            terminal_emitted,
            cancel,
            job_staging,
            final_dir,
            &final_tag,
            jobs,
        )
        .await;
    }

    let is_mp3 = msg.media_type.eq_ignore_ascii_case("MP3");
    let is_m4a = msg.media_type.eq_ignore_ascii_case("M4A");
    let is_aac = msg.media_type.eq_ignore_ascii_case("AAC");
    let is_wav = msg.media_type.eq_ignore_ascii_case("WAV");
    let is_opus = msg.media_type.eq_ignore_ascii_case("OPUS")
        || msg.media_type.eq_ignore_ascii_case("WEBM-AUDIO");
    let is_audio = is_mp3 || is_m4a || is_aac || is_wav || is_opus;
    let is_mp4_req = msg.media_type.eq_ignore_ascii_case("MP4");
    let is_webm_req = msg.media_type.eq_ignore_ascii_case("WEBM");
    let is_yt_url = is_allowed_youtube_url(&msg.url);

    let format_spec = if is_m4a || is_aac {
        "m4a".to_string()
    } else if is_opus {
        "opus".to_string()
    } else if is_audio {
        "bestaudio".to_string()
    } else {
        resolve_video_format_spec(&msg.quality)
    };

    let (forward_headers, _ua_override) = build_forward_headers(msg, cfg.allow_local_test_url);
    let raw_template = job_staging.join("%(title)s.%(ext)s");
    let ruvid_cfg = RuvidConfig::default();
    let dl_job = DownloadJob {
        url: msg.url.clone(),
        output_template: Some(raw_template),
        format_spec,
        jobs,
        resume: false,
        overwrite: true,
        limit_rate: None,
        retry_count: 3,
        timeout_seconds: 30,
        proxy: None,
        headers: forward_headers,
        write_manifest: None,
        to_stdout: false,
        subtitles: false,
        subtitles_lang: None,
        sub_format: "vtt".to_string(),
        auto_subs: false,
        audio_lang: {
            let trimmed = msg.audio_lang.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        },
        split_chapters: false,
        clip: None,
        start_time: None,
        end_time: None,
        duration_seconds: None,
        allow_private_net: cfg.allow_private_net,
    };

    let out_cb = Arc::clone(out);
    let job_id_cb = msg.job_id.clone();
    let max_percent_dl = Arc::clone(max_percent);
    let term_cb = Arc::clone(terminal_emitted);
    let dl_started = Instant::now();
    let progress_cb: ProgressCallback = Arc::new(move |downloaded, total| {
        let elapsed_s = dl_started.elapsed().as_secs_f64().max(0.05);
        let speed_mb = (downloaded as f64 / (1024.0 * 1024.0)) / elapsed_s;
        let dl_mb = downloaded as f64 / (1024.0 * 1024.0);
        let (raw_pct, status) = match total {
            Some(tot) if tot > 0 => {
                let tot_mb = tot as f64 / (1024.0 * 1024.0);
                let frac = (downloaded as f64 / tot as f64).clamp(0.0, 1.0);
                let p = 12 + (frac * 68.0).round() as u64;
                (
                    p.min(80),
                    format!("İndiriliyor: {dl_mb:.1} / {tot_mb:.1} MB ({speed_mb:.1} MB/sn)"),
                )
            }
            _ => (
                smooth_unknown_total_percent(downloaded),
                format!("İndiriliyor: {dl_mb:.1} MB ({speed_mb:.1} MB/sn)"),
            ),
        };
        let pct = advance_monotonic_percent(&max_percent_dl, raw_pct);
        send_non_terminal_message(
            &out_cb,
            &term_cb,
            &json!({
                "jobId": job_id_cb,
                "percent": pct,
                "jobs": jobs,
                "speed": format!("{speed_mb:.1} MB/s"),
                "status": status,
                "stage": "download",
                "stageDetail": status,
                "stageTimestamp": format_utc_timestamp()
            }),
        );
    });

    let out_stage = Arc::clone(out);
    let job_id_stage = msg.job_id.clone();
    let max_percent_stage = Arc::clone(max_percent);
    let term_stage = Arc::clone(terminal_emitted);
    let stage_cb: StageCallback = Arc::new(move |ev| {
        let mapped_stage = if ev.stage == "done" {
            "download"
        } else {
            ev.stage.as_str()
        };
        let detail = redact_query_secrets(&ev.detail);
        let pct = if let Some(hint) = ev.percent_hint {
            advance_monotonic_percent(&max_percent_stage, u64::from(hint).min(80))
        } else {
            max_percent_stage.load(Ordering::Relaxed)
        };
        send_non_terminal_message(
            &out_stage,
            &term_stage,
            &json!({
                "jobId": job_id_stage,
                "percent": pct,
                "jobs": jobs,
                "status": detail,
                "stage": mapped_stage,
                "stageDetail": detail,
                "stageTimestamp": format_utc_timestamp()
            }),
        );
    });

    let thumb_task = if is_yt_url {
        let thumb_url_clone = msg.url.clone();
        let allow_priv = cfg.allow_private_net;
        Some(tokio::spawn(async move {
            fetch_youtube_thumbnail_bytes(&thumb_url_clone, allow_priv).await
        }))
    } else {
        None
    };

    let mut hybrid_outcome = None;
    if is_yt_url && is_audio && is_allowed_direct_stream_url(&msg.direct_audio_url, cfg.allow_local_test_url) {
        send_non_terminal_message(
            out,
            terminal_emitted,
            &json!({
                "jobId": job_id,
                "percent": 12,
                "status": "Tarayıcı ses akışı doğrudan indiriliyor (0ms hibrit yol)...",
                "stage": "hybrid",
                "stageDetail": "Tarayıcı ses akışı doğrudan indiriliyor (0ms hibrit yol)",
                "stageTimestamp": format_utc_timestamp()
            }),
        );
        let direct_job = DownloadJob {
            url: msg.direct_audio_url.clone(),
            output_template: Some(job_staging.join("hybrid_audio.%(ext)s")),
            format_spec: "best".to_string(),
            jobs,
            resume: false,
            overwrite: true,
            limit_rate: None,
            retry_count: 1,
            timeout_seconds: 25,
            proxy: None,
            headers: build_youtube_direct_headers(msg),
            write_manifest: None,
            to_stdout: false,
            subtitles: false,
            subtitles_lang: None,
            sub_format: "vtt".to_string(),
            auto_subs: false,
            audio_lang: None,
            split_chapters: false,
            clip: None,
            start_time: None,
            end_time: None,
            duration_seconds: None,
            allow_private_net: cfg.allow_private_net,
        };
        match execute_download_with_control(
            &ruvid_cfg,
            direct_job,
            false,
            Some(progress_cb.clone()),
            Some(stage_cb.clone()),
            Some(cancel.clone()),
        )
        .await
        {
            Ok(o) => hybrid_outcome = Some(o),
            Err(e) if cancel.is_cancelled() || matches!(e, ruvid::RuviError::Cancelled(_)) => {
                if let Some(t) = thumb_task {
                    t.abort();
                }
                return Err(JobFailure {
                    status: "İptal edildi".to_string(),
                    error: "Kullanıcı iptal etti.".to_string(),
                    stage: "cancelled",
                    partial_dest: None,
                });
            }
            Err(_) => {
                send_non_terminal_message(
                    out,
                    terminal_emitted,
                    &json!({
                        "jobId": job_id,
                        "percent": 12,
                        "status": "Tarayıcı hızlı yolu başarısız, Innertube motoruna geçiliyor...",
                        "stage": "fallback",
                        "stageDetail": "Tarayıcı hızlı yolu başarısız, Innertube motoruna geçiliyor",
                        "stageTimestamp": format_utc_timestamp()
                    }),
                );
            }
        }
    } else if is_yt_url
        && !is_audio
        && is_allowed_direct_stream_url(&msg.direct_video_url, cfg.allow_local_test_url)
        && is_allowed_direct_stream_url(&msg.direct_audio_url, cfg.allow_local_test_url)
    {
        send_non_terminal_message(
            out,
            terminal_emitted,
            &json!({
                "jobId": job_id,
                "percent": 12,
                "status": "Tarayıcı video+ses akışı doğrudan indiriliyor (0ms hibrit yol)...",
                "stage": "hybrid",
                "stageDetail": "Tarayıcı video+ses akışı doğrudan indiriliyor (0ms hibrit yol)",
                "stageTimestamp": format_utc_timestamp()
            }),
        );
        let direct_headers = build_youtube_direct_headers(msg);
        let v_job = DownloadJob {
            url: msg.direct_video_url.clone(),
            output_template: Some(job_staging.join("hybrid_video.%(ext)s")),
            format_spec: "best".to_string(),
            jobs,
            resume: false,
            overwrite: true,
            limit_rate: None,
            retry_count: 1,
            timeout_seconds: 25,
            proxy: None,
            headers: direct_headers.clone(),
            write_manifest: None,
            to_stdout: false,
            subtitles: false,
            subtitles_lang: None,
            sub_format: "vtt".to_string(),
            auto_subs: false,
            audio_lang: None,
            split_chapters: false,
            clip: None,
            start_time: None,
            end_time: None,
            duration_seconds: None,
            allow_private_net: cfg.allow_private_net,
        };
        let a_job = DownloadJob {
            url: msg.direct_audio_url.clone(),
            output_template: Some(job_staging.join("hybrid_audio.%(ext)s")),
            format_spec: "best".to_string(),
            jobs,
            resume: false,
            overwrite: true,
            limit_rate: None,
            retry_count: 1,
            timeout_seconds: 25,
            proxy: None,
            headers: direct_headers,
            write_manifest: None,
            to_stdout: false,
            subtitles: false,
            subtitles_lang: None,
            sub_format: "vtt".to_string(),
            auto_subs: false,
            audio_lang: None,
            split_chapters: false,
            clip: None,
            start_time: None,
            end_time: None,
            duration_seconds: None,
            allow_private_net: cfg.allow_private_net,
        };
        let dual_res = tokio::try_join!(
            execute_download_with_control(
                &ruvid_cfg,
                v_job,
                false,
                Some(progress_cb.clone()),
                Some(stage_cb.clone()),
                Some(cancel.clone()),
            ),
            execute_download_with_control(
                &ruvid_cfg,
                a_job,
                false,
                None,
                None,
                Some(cancel.clone()),
            )
        );
        match dual_res {
            Ok((mut vo, ao)) => {
                let merged_path = job_staging.join("hybrid_merged.mp4");
                let backend = ruvic::backend::native::NativeMediaBackend::new();
                let ruvic_cfg = ruvic::config::RuvicConfig::default();
                let remux_req = RemuxRequest {
                    input: PathBuf::from(&vo.output_path),
                    secondary_input: Some(PathBuf::from(&ao.output_path)),
                    output: merged_path.clone(),
                    overwrite: true,
                    video_stream: None,
                    audio_stream: None,
                };
                if execute_remux(&backend, &ruvic_cfg, remux_req, false)
                    .await
                    .is_ok()
                    && merged_path.is_file()
                {
                    let _ = std::fs::remove_file(&vo.output_path);
                    let _ = std::fs::remove_file(&ao.output_path);
                    vo.output_path = merged_path.to_string_lossy().into_owned();
                    vo.bytes_downloaded += ao.bytes_downloaded;
                    hybrid_outcome = Some(vo);
                } else {
                    let _ = std::fs::remove_file(&vo.output_path);
                    let _ = std::fs::remove_file(&ao.output_path);
                    let _ = std::fs::remove_file(&merged_path);
                }
            }
            Err(e) if cancel.is_cancelled() || matches!(e, ruvid::RuviError::Cancelled(_)) => {
                if let Some(t) = thumb_task {
                    t.abort();
                }
                return Err(JobFailure {
                    status: "İptal edildi".to_string(),
                    error: "Kullanıcı iptal etti.".to_string(),
                    stage: "cancelled",
                    partial_dest: None,
                });
            }
            Err(_) => {
                send_non_terminal_message(
                    out,
                    terminal_emitted,
                    &json!({
                        "jobId": job_id,
                        "percent": 12,
                        "status": "Tarayıcı hızlı yolu başarısız, Innertube motoruna geçiliyor...",
                        "stage": "fallback",
                        "stageDetail": "Tarayıcı hızlı yolu başarısız, Innertube motoruna geçiliyor",
                        "stageTimestamp": format_utc_timestamp()
                    }),
                );
            }
        }
    }

    let outcome = if let Some(ho) = hybrid_outcome {
        ho
    } else {
        match execute_download_with_control(
            &ruvid_cfg,
            dl_job,
            false,
            Some(progress_cb),
            Some(stage_cb),
            Some(cancel.clone()),
        )
        .await
        {
            Ok(o) => o,
            Err(e) => {
                if let Some(t) = thumb_task {
                    t.abort();
                }
                if cancel.is_cancelled() || matches!(e, ruvid::RuviError::Cancelled(_)) {
                    return Err(JobFailure {
                        status: "İptal edildi".to_string(),
                        error: "Kullanıcı iptal etti.".to_string(),
                        stage: "cancelled",
                        partial_dest: None,
                    });
                }
                return Err(JobFailure {
                    status: "İndirme başarısız".to_string(),
                    error: redact_query_secrets(&e.to_string()),
                    stage: "error",
                    partial_dest: None,
                });
            }
        }
    };

    let cover_bytes = if let Some(t) = thumb_task {
        t.await.ok().flatten()
    } else {
        None
    };

    if cancel.is_cancelled() {
        return Err(JobFailure {
            status: "İptal edildi".to_string(),
            error: "Kullanıcı iptal etti.".to_string(),
            stage: "cancelled",
            partial_dest: None,
        });
    }

    log_event(&format!(
        "DOWNLOAD_RES jobId={job_id} stream={} bytes={} path={}",
        outcome.stream_id, outcome.bytes_downloaded, outcome.output_path
    ));

    let mut working_path = PathBuf::from(&outcome.output_path);
    let effective_title = resolve_effective_title(
        &outcome.title,
        &msg.suggested_filename,
        &msg.title,
        &msg.url,
    );
    let mut clean_title = sanitize_filename(&effective_title);
    if clean_title.chars().count() > 100 {
        clean_title = clean_title.chars().take(100).collect();
    }
    if clean_title.is_empty() {
        clean_title = "RuviTube_Media".to_string();
    }

    let backend = NativeMediaBackend::new();
    let ruvic_cfg = RuvicConfig::default();

    let clip_start_str = msg.clip.as_ref().map(|c| format!("{:.3}", c.start_sec));
    let clip_dur = msg
        .clip
        .as_ref()
        .map(|c| (c.end_sec - c.start_sec).max(0.1));

    // For supported video/M4A/AAC containers, trim directly first; for MP3/WAV, decode+slice in one pass!
    if !is_mp3
        && !is_wav
        && let Some(ref c) = msg.clip
    {
        let src_ext = working_path
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty())
            .unwrap_or("mp4")
            .to_ascii_lowercase();
        let trim_supported = matches!(
            src_ext.as_str(),
            "mp4" | "m4v" | "fmp4" | "mov" | "m4a" | "webm" | "mkv"
        );
        if trim_supported {
            let trim_pct = advance_monotonic_percent(max_percent, 82);
            send_non_terminal_message(
                out,
                terminal_emitted,
                &json!({
                    "jobId": job_id,
                    "percent": trim_pct,
                    "status": "ruvic saf Rust medya motoru ile kesit kırpılıyor...",
                    "stage": "trim",
                    "stageDetail": "ruvic saf Rust medya motoru ile kesit kırpılıyor...",
                    "stageTimestamp": format_utc_timestamp()
                }),
            );
            let trimmed_path = job_staging.join(format!("{clean_title} [{final_tag}].{src_ext}"));
            let trim_req = TrimRequest {
                input: working_path.clone(),
                output: trimmed_path.clone(),
                start: format!("{:.3}", c.start_sec),
                end: None,
                duration: Some((c.end_sec - c.start_sec).max(0.1)),
                reencode: false,
                overwrite: true,
            };
            if let Err(e) = execute_trim(&backend, &ruvic_cfg, trim_req, false).await {
                return Err(JobFailure {
                    status: "Kesit hatası".to_string(),
                    error: redact_query_secrets(&e.to_string()),
                    stage: "error",
                    partial_dest: None,
                });
            }
            let _ = std::fs::remove_file(&working_path);
            working_path = trimmed_path;
        } else {
            send_non_terminal_message(
                out,
                terminal_emitted,
                &json!({
                    "jobId": job_id,
                    "percent": max_percent.load(Ordering::Relaxed),
                    "jobs": jobs,
                    "status": format!("Kesit kırpma .{src_ext} kapsayıcısı için desteklenmiyor; tam akış korunuyor."),
                    "stage": "fallback",
                    "stageDetail": format!("Clip trim skipped for unsupported .{src_ext} container"),
                    "stageTimestamp": format_utc_timestamp()
                }),
            );
        }
    }

    if cancel.is_cancelled() {
        return Err(JobFailure {
            status: "İptal edildi".to_string(),
            error: "Kullanıcı iptal etti.".to_string(),
            stage: "cancelled",
            partial_dest: None,
        });
    }

    let working_ext = working_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let working_has_mp4_audio_table = working_ext == "mp4"
        && (is_aac || is_m4a)
        && probe_media_file(&working_path)
            .map(|p| p.track_tables.iter().any(|t| t.handler_type == *b"soun"))
            .unwrap_or(false);

    let extract_aac_from_fallback_mp4 = is_m4a && working_has_mp4_audio_table;
    let extract_aac_for_aac =
        is_aac && (working_ext == "m4a" || (working_ext == "mp4" && working_has_mp4_audio_table));

    let incompatible_mp4 = is_mp4_req && !matches!(working_ext.as_str(), "mp4" | "m4v" | "fmp4");
    let incompatible_webm = is_webm_req && working_ext != "webm";

    if incompatible_mp4 || incompatible_webm {
        let preserved_ext = if working_ext.is_empty() {
            "bin"
        } else {
            working_ext.as_str()
        };
        let fallback_msg =
            format!("İstenen kapsayıcı uyumsuz; orijinal .{preserved_ext} dosyası korundu.");
        send_non_terminal_message(
            out,
            terminal_emitted,
            &json!({
                "jobId": job_id,
                "percent": max_percent.load(Ordering::Relaxed),
                "jobs": jobs,
                "status": fallback_msg,
                "stage": "fallback",
                "stageDetail": fallback_msg,
                "stageTimestamp": format_utc_timestamp()
            }),
        );
    } else if is_aac && !extract_aac_for_aac {
        let (status_msg, stage_detail) = if working_ext == "mp4" {
            (
                "AAC fallback: MP4 kapsayıcı korunuyor",
                "AAC fallback landed on MP4 without demuxable AAC table; preserving MP4 container",
            )
        } else {
            (
                "AAC fallback: WebM/Opus veya TS ses korunuyor",
                "AAC fallback landed on non-MP4 stream; preserving playable container",
            )
        };
        send_non_terminal_message(
            out,
            terminal_emitted,
            &json!({
                "jobId": job_id,
                "percent": max_percent.load(Ordering::Relaxed),
                "jobs": jobs,
                "status": status_msg,
                "stage": "fallback",
                "stageDetail": stage_detail,
                "stageTimestamp": format_utc_timestamp()
            }),
        );
    } else if is_m4a && working_ext == "mp4" && !extract_aac_from_fallback_mp4 {
        send_non_terminal_message(
            out,
            terminal_emitted,
            &json!({
                "jobId": job_id,
                "percent": max_percent.load(Ordering::Relaxed),
                "jobs": jobs,
                "status": "M4A fallback: MP4 kapsayıcı korunuyor",
                "stage": "fallback",
                "stageDetail": "M4A fallback landed on muxed MP4 without demuxable AAC table; preserving MP4 container",
                "stageTimestamp": format_utc_timestamp()
            }),
        );
    } else if is_m4a && working_ext == "ts" {
        send_non_terminal_message(
            out,
            terminal_emitted,
            &json!({
                "jobId": job_id,
                "percent": max_percent.load(Ordering::Relaxed),
                "jobs": jobs,
                "status": "M4A fallback: TS akışı korunuyor",
                "stage": "fallback",
                "stageDetail": "M4A fallback landed on MPEG-TS HLS stream; preserving .ts container",
                "stageTimestamp": format_utc_timestamp()
            }),
        );
    }

    let final_ext = if is_mp3 {
        "mp3"
    } else if is_wav {
        "wav"
    } else if extract_aac_for_aac || extract_aac_from_fallback_mp4 {
        "aac"
    } else if is_aac {
        if working_ext.is_empty() {
            "aac"
        } else {
            working_ext.as_str()
        }
    } else if is_m4a {
        match working_ext.as_str() {
            "m4a" => "m4a",
            "webm" => "webm",
            "mp4" => "mp4",
            _ => {
                if working_ext.is_empty() {
                    "m4a"
                } else {
                    working_ext.as_str()
                }
            }
        }
    } else if (is_mp4_req && !incompatible_mp4) || working_ext.is_empty() {
        "mp4"
    } else {
        working_ext.as_str()
    };
    let final_file_name = format!("{clean_title} [{final_tag}].{final_ext}");
    let final_dest = final_dir.join(&final_file_name);

    if is_mp3 || is_wav || extract_aac_for_aac || extract_aac_from_fallback_mp4 {
        let label = if is_mp3 {
            "MP3"
        } else if is_wav {
            "WAV"
        } else {
            "AAC"
        };
        let conv_start_pct = advance_monotonic_percent(max_percent, 88);
        let conv_status = format!("ruvic saf Rust motoru ile {label}'e dönüştürülüyor...");
        send_non_terminal_message(
            out,
            terminal_emitted,
            &json!({
                "jobId": job_id,
                "percent": conv_start_pct,
                "status": conv_status,
                "stage": "ruvic_convert",
                "stageDetail": conv_status,
                "stageTimestamp": format_utc_timestamp()
            }),
        );
        let bitrate = if is_mp3 {
            Some(normalize_mp3_bitrate_arg(&msg.quality))
        } else {
            None
        };
        log_event(&format!(
            "CONVERT_START jobId={job_id} to={final_ext} bitrate={bitrate:?}"
        ));
        let audio_req = ExtractAudioRequest {
            input: working_path.clone(),
            output: final_dest.clone(),
            to: Some(final_ext.to_string()),
            copy: extract_aac_for_aac || extract_aac_from_fallback_mp4,
            overwrite: true,
            audio_stream: None,
            bitrate,
            start: if is_mp3 || is_wav {
                clip_start_str
            } else {
                None
            },
            duration: if is_mp3 || is_wav { clip_dur } else { None },
        };
        send_non_terminal_message(
            out,
            terminal_emitted,
            &json!({
                "jobId": job_id,
                "percent": max_percent.load(Ordering::Relaxed),
                "jobs": jobs,
                "status": format!("Medya analiz ediliyor ({working_ext})..."),
                "stage": "probe",
                "stageDetail": format!("Probing {}", working_path.file_name().and_then(|n| n.to_str()).unwrap_or("input")),
                "stageTimestamp": format_utc_timestamp()
            }),
        );
        let source_duration = backend
            .probe(&working_path)
            .await
            .ok()
            .and_then(|info| info.container.duration_seconds);
        let conversion_duration = clip_dur.or(source_duration);
        let progress = NativeProgressSink {
            out: Arc::clone(out),
            job_id: msg.job_id.clone(),
            total_duration_us: conversion_duration
                .filter(|duration| duration.is_finite() && *duration > 0.0)
                .map(|duration| (duration * 1_000_000.0) as u64),
            label,
            max_percent: Arc::clone(max_percent),
            terminal_emitted: Arc::clone(terminal_emitted),
        };
        if let Err(e) =
            execute_extract_audio_with_sink(&backend, &ruvic_cfg, audio_req, &progress).await
        {
            if (is_mp3 || is_wav) && working_ext == "ts" {
                let err_redacted = redact_query_secrets(&format!(
                    "HLS (.ts) akışı doğrudan {label} dönüşümü için desteklenmiyor; doğrudan ses/MP4 akışı bulunamadı."
                ));
                log_event(&format!(
                    "CONVERT_UNSUPPORTED jobId={job_id} ext=ts to={label}"
                ));
                return Err(JobFailure {
                    status: format!("{label} dönüşüm hatası"),
                    error: err_redacted,
                    stage: "error",
                    partial_dest: Some(final_dest),
                });
            }
            return Err(JobFailure {
                status: format!("{label} dönüşüm hatası"),
                error: redact_query_secrets(&e.to_string()),
                stage: "error",
                partial_dest: Some(final_dest),
            });
        }
        let _ = std::fs::remove_file(&working_path);
    } else if is_mp4_req
        && !incompatible_mp4
        && (!is_yt_url || working_ext != "mp4")
        && probe_media_file(&working_path)
            .map(|p| p.ftyp_len > 0)
            .unwrap_or(false)
    {
        let remux_req = RemuxRequest {
            input: working_path.clone(),
            secondary_input: None,
            output: final_dest.clone(),
            overwrite: true,
            video_stream: None,
            audio_stream: None,
        };
        if execute_remux(&backend, &ruvic_cfg, remux_req, false)
            .await
            .is_err()
        {
            if final_dest.exists() {
                let _ = std::fs::remove_file(&final_dest);
            }
            if std::fs::rename(&working_path, &final_dest).is_err() {
                std::fs::copy(&working_path, &final_dest).map_err(|e| JobFailure {
                    status: "Dosya taşıma hatası".to_string(),
                    error: redact_query_secrets(&e.to_string()),
                    stage: "error",
                    partial_dest: Some(final_dest.clone()),
                })?;
            }
        }
        let _ = std::fs::remove_file(&working_path);
    } else if is_m4a
        && msg.clip.is_some()
        && working_path.extension().and_then(|e| e.to_str()) == Some("m4a")
    {
        let remux_req = RemuxRequest {
            input: working_path.clone(),
            secondary_input: None,
            output: final_dest.clone(),
            overwrite: true,
            video_stream: None,
            audio_stream: None,
        };
        if execute_remux(&backend, &ruvic_cfg, remux_req, false)
            .await
            .is_err()
        {
            if final_dest.exists() {
                let _ = std::fs::remove_file(&final_dest);
            }
            if std::fs::rename(&working_path, &final_dest).is_err() {
                let _ = std::fs::copy(&working_path, &final_dest);
            }
        }
        let _ = std::fs::remove_file(&working_path);
    } else {
        if final_dest.exists() {
            let _ = std::fs::remove_file(&final_dest);
        }
        if std::fs::rename(&working_path, &final_dest).is_err() {
            std::fs::copy(&working_path, &final_dest).map_err(|e| JobFailure {
                status: "Dosya taşıma hatası".to_string(),
                error: redact_query_secrets(&e.to_string()),
                stage: "error",
                partial_dest: Some(final_dest.clone()),
            })?;
            let _ = std::fs::remove_file(&working_path);
        }
    }

    if cancel.is_cancelled() {
        return Err(JobFailure {
            status: "İptal edildi".to_string(),
            error: "Kullanıcı iptal etti.".to_string(),
            stage: "cancelled",
            partial_dest: Some(final_dest),
        });
    }

    // Embed rich album/artist/title/year/cover-art metadata into MP3 and fMP4 (.mp4 / .m4a) outputs.
    if is_mp3 || final_ext.eq_ignore_ascii_case("mp4") || final_ext.eq_ignore_ascii_case("m4a") {
        send_non_terminal_message(
            out,
            terminal_emitted,
            &json!({
                "jobId": job_id,
                "percent": max_percent.load(Ordering::Relaxed),
                "jobs": jobs,
                "status": "Meta veriler işleniyor...",
                "stage": "metadata",
                "stageDetail": format!("Writing metadata tags to .{final_ext}"),
                "stageTimestamp": format_utc_timestamp()
            }),
        );
    }
    let channel_hint = (!msg.channel.trim().is_empty()).then_some(msg.channel.trim());
    let mut rich_meta =
        parse_smart_title_metadata(&effective_title, channel_hint, Some(msg.url.as_str()));
    if !is_yt_url && channel_hint.is_none() && rich_meta.artist.as_deref() == Some("YouTube Music")
    {
        rich_meta.artist = Some("RuviTube".to_string());
    }
    if let Some(ref c) = msg.clip
        && let Some(ref chap) = c.chapter_title
        && !chap.trim().is_empty()
    {
        rich_meta.title = Some(chap.trim().to_string());
    }
    rich_meta.cover_jpeg = cover_bytes;

    let default_artist = if is_yt_url { "YouTube" } else { "RuviTube" };
    if is_mp3 {
        let _ = write_id3v23_to_mp3_file(&final_dest, &rich_meta);
    } else if final_ext.eq_ignore_ascii_case("mp4") || final_ext.eq_ignore_ascii_case("m4a") {
        let _ = inject_fmp4_itunes_metadata_file(
            &final_dest,
            rich_meta.title.as_deref().unwrap_or(&clean_title),
            rich_meta.artist.as_deref().unwrap_or(default_artist),
            rich_meta.album.as_deref().unwrap_or(&clean_title),
            rich_meta.year.as_deref().unwrap_or("2026"),
            rich_meta.comment.as_deref().unwrap_or(&msg.url),
            rich_meta.cover_jpeg.as_deref(),
        );
    }

    let file_size = std::fs::metadata(&final_dest).map(|m| m.len()).unwrap_or(0);
    Ok(JobSuccess {
        file_name: final_file_name,
        final_dest,
        file_size,
    })
}

#[derive(Serialize)]
struct PingResponse {
    ok: bool,
    version: &'static str,
    #[serde(rename = "hostVersion")]
    host_version: &'static str,
    engine: &'static str,
    port: u16,
    capabilities: &'static [&'static str],
}

fn handle_sync_message<W: Write>(msg: &IncomingMessage, out: &Arc<Mutex<W>>) -> bool {
    match msg.action.as_str() {
        "ping" => {
            let resp = PingResponse {
                ok: true,
                version: "2.2.0",
                host_version: env!("CARGO_PKG_VERSION"),
                engine: "ruvid+ruvic-rust",
                port: 0,
                capabilities: &[
                    "youtube", "http", "hls", "dash", "mp3", "m4a", "wav", "aac", "opus",
                    "subtitle", "trim", "cancel",
                ],
            };
            if let Ok(v) = serde_json::to_value(resp) {
                send_native_message(out, &v);
            }
            true
        }
        "open_file" => {
            match validate_download_path(&msg.file_path) {
                Ok(valid_path) => {
                    let _ = std::process::Command::new("explorer.exe")
                        .arg(valid_path.as_os_str())
                        .spawn();
                    send_native_message(out, &json!({"ok": true}));
                }
                Err(e) => {
                    send_native_message(out, &json!({"ok": false, "error": e}));
                }
            }
            true
        }
        "open_folder" => {
            let folder = HostRuntimeConfig::from_env().download_dir;
            let _ = std::fs::create_dir_all(&folder);
            let _ = std::process::Command::new("explorer.exe")
                .arg(folder.as_os_str())
                .current_dir(Path::new("C:\\Windows"))
                .spawn();
            send_native_message(out, &json!({"ok": true}));
            true
        }
        "install_extension_update" => {
            let result = run_extension_update(&msg.version, &msg.url);
            match result {
                Ok(()) => send_native_message(
                    out,
                    &json!({
                        "action": "extension_update_result",
                        "ok": true,
                        "version": msg.version
                    }),
                ),
                Err(error) => send_native_message(
                    out,
                    &json!({
                        "action": "extension_update_result",
                        "ok": false,
                        "version": msg.version,
                        "error": error
                    }),
                ),
            }
            true
        }
        "download" | "probe" | "playlist" | "cancel" => false,
        other => {
            send_native_message(
                out,
                &json!({
                    "jobId": msg.job_id,
                    "done": true,
                    "ok": false,
                    "error": format!("Bilinmeyen işlem: {other}")
                }),
            );
            true
        }
    }
}

fn run_extension_update(version: &str, url: &str) -> Result<(), String> {
    if !is_allowed_extension_update_request(version, url) {
        return Err("Güncelleme sürümü veya adresi geçersiz.".to_string());
    }

    let app_dir = std::env::current_exe()
        .map_err(|e| format!("NativeHost konumu bulunamadı: {e}"))?
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "NativeHost kurulum klasörü bulunamadı.".to_string())?;
    let script = app_dir.join("Update-Extension.ps1");
    if !script.is_file() {
        return Err(
            "Otomatik güncelleme bileşeni kurulu değil; All-in-One kurulumunu bir kez çalıştırın."
                .to_string(),
        );
    }

    let output = std::process::Command::new("powershell.exe")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script)
        .arg("-Version")
        .arg(version)
        .arg("-Url")
        .arg(url)
        .output()
        .map_err(|e| format!("Güncelleme aracı başlatılamadı: {e}"))?;

    if output.status.success() {
        Ok(())
    } else {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if detail.is_empty() {
            format!("Güncelleme aracı hata kodu {} ile kapandı.", output.status)
        } else {
            detail.chars().take(500).collect()
        })
    }
}

fn is_allowed_extension_update_request(version: &str, url: &str) -> bool {
    let version_parts: Vec<&str> = version.split('.').collect();
    if version_parts.len() != 3
        || version_parts
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return false;
    }

    let source_url = "https://github.com/mtahiryilmazz/RuviTools/archive/refs/heads/main.zip";
    let release_url = format!(
        "https://github.com/mtahiryilmazz/RuviTools/releases/download/v{version}/RuviTube-v{version}-chrome.zip"
    );
    url == source_url || url == release_url
}

#[cfg(test)]
fn process_native_stream_sync<R: Read, W: Write>(
    mut reader: R,
    out: Arc<Mutex<W>>,
    mut on_async: impl FnMut(IncomingMessage, Arc<Mutex<W>>),
) {
    while let Ok(Some(buf)) = read_native_frame(&mut reader) {
        let parsed: Result<IncomingMessage, _> = serde_json::from_slice(&buf);
        let Ok(msg) = parsed else {
            send_native_message(
                &out,
                &json!({
                    "jobId": "",
                    "done": true,
                    "ok": false,
                    "error": "Geçersiz JSON mesajı."
                }),
            );
            continue;
        };

        if !handle_sync_message(&msg, &out) {
            on_async(msg, out.clone());
        }
    }
}

async fn run_native_stream_async<R: Read + Send + 'static, W: Write + Send + 'static>(
    mut reader: R,
    out: Arc<Mutex<W>>,
    cfg: HostRuntimeConfig,
) {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<IncomingMessage, ()>>(64);
    let reader_handle = tokio::task::spawn_blocking(move || {
        while let Ok(Some(buf)) = read_native_frame(&mut reader) {
            let item = serde_json::from_slice::<IncomingMessage>(&buf).map_err(|_| ());
            if tx.blocking_send(item).is_err() {
                break;
            }
        }
    });

    let active_jobs: ActiveJobs = Arc::new(Mutex::new(HashMap::new()));
    let mut handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    while let Some(item) = rx.recv().await {
        let msg = match item {
            Ok(m) => m,
            Err(()) => {
                send_native_message(
                    &out,
                    &json!({
                        "jobId": "",
                        "done": true,
                        "ok": false,
                        "error": "Geçersiz JSON mesajı."
                    }),
                );
                continue;
            }
        };

        if handle_sync_message(&msg, &out) {
            continue;
        }

        if msg.action == "cancel" {
            handle_cancel_message(&msg.job_id, &active_jobs, &out);
            continue;
        }

        handles.retain(|h| !h.is_finished());
        let out_clone = Arc::clone(&out);
        let cfg_clone = cfg.clone();
        if msg.action == "playlist" {
            handles.push(tokio::spawn(async move {
                handle_playlist_job(msg, out_clone).await;
            }));
        } else if msg.action == "probe" {
            handles.push(tokio::spawn(async move {
                handle_probe_job(msg, out_clone, cfg_clone).await;
            }));
        } else {
            let active_clone = Arc::clone(&active_jobs);
            let pre_entry = if is_valid_job_id(&msg.job_id) {
                Some(register_or_get_active_job(&active_jobs, &msg.job_id))
            } else {
                None
            };
            handles.push(tokio::spawn(async move {
                handle_download_job_controlled(msg, out_clone, cfg_clone, active_clone, pre_entry)
                    .await;
            }));
        }
    }

    let _ = reader_handle.await;
    for h in handles {
        let _ = h.await;
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("RuviTube NativeHost 2.2.0 (ruvid+ruvic pure-Rust in-process)");
        return;
    }

    let cfg = HostRuntimeConfig::from_env();
    log_event(&format!("HOST_START v2.2.0 pid={}", std::process::id()));
    let stdout_lock = Arc::new(Mutex::new(io::stdout()));
    run_native_stream_async(io::stdin(), stdout_lock, cfg).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_update_request_is_limited_to_ruvitools_archives() {
        assert!(is_allowed_extension_update_request(
            "2.7.0",
            "https://github.com/mtahiryilmazz/RuviTools/archive/refs/heads/main.zip"
        ));
        assert!(is_allowed_extension_update_request(
            "2.7.0",
            "https://github.com/mtahiryilmazz/RuviTools/releases/download/v2.7.0/RuviTube-v2.7.0-chrome.zip"
        ));
        assert!(!is_allowed_extension_update_request(
            "2.7.0",
            "https://example.com/RuviTube-v2.7.0-chrome.zip"
        ));
        assert!(!is_allowed_extension_update_request(
            "2.7.0",
            "https://github.com/mtahiryilmazz/RuviTools/releases/download/v2.6.0/RuviTube-v2.6.0-chrome.zip"
        ));
        assert!(!is_allowed_extension_update_request(
            "2.7",
            "https://github.com/mtahiryilmazz/RuviTools/archive/refs/heads/main.zip"
        ));
    }

    #[test]
    fn test_validate_clip_normal() {
        let clip = ClipSpec {
            start_sec: 10.0,
            end_sec: 30.0,
            chapter_title: None,
        };
        assert!(validate_clip(&clip).is_ok());
    }

    #[test]
    fn test_validate_clip_long_duration_over_6h() {
        let clip = ClipSpec {
            start_sec: 0.0,
            end_sec: 36738.125,
            chapter_title: None,
        };
        assert!(validate_clip(&clip).is_ok());
    }

    #[test]
    fn test_validate_clip_over_24h() {
        let clip = ClipSpec {
            start_sec: 86500.0,
            end_sec: 86600.0,
            chapter_title: None,
        };
        assert!(validate_clip(&clip).is_ok());
    }

    #[test]
    fn test_validate_clip_ultra_long_100h() {
        let clip = ClipSpec {
            start_sec: 0.0,
            end_sec: 360000.0,
            chapter_title: None,
        };
        assert!(validate_clip(&clip).is_ok());
    }

    #[test]
    fn test_validate_clip_invalid_negative_start() {
        let clip = ClipSpec {
            start_sec: -1.0,
            end_sec: 10.0,
            chapter_title: None,
        };
        assert_eq!(
            validate_clip(&clip),
            Err("Kesit bitişi başlangıçtan sonra olmalı.")
        );
    }

    #[test]
    fn test_validate_clip_invalid_end_before_start() {
        let clip = ClipSpec {
            start_sec: 20.0,
            end_sec: 10.0,
            chapter_title: None,
        };
        assert_eq!(
            validate_clip(&clip),
            Err("Kesit bitişi başlangıçtan sonra olmalı.")
        );
    }

    #[test]
    fn test_validate_clip_invalid_equal_start_end() {
        let clip = ClipSpec {
            start_sec: 10.0,
            end_sec: 10.0,
            chapter_title: None,
        };
        assert_eq!(
            validate_clip(&clip),
            Err("Kesit bitişi başlangıçtan sonra olmalı.")
        );
    }

    #[test]
    fn test_validate_clip_invalid_nan() {
        let clip = ClipSpec {
            start_sec: f64::NAN,
            end_sec: 10.0,
            chapter_title: None,
        };
        assert_eq!(validate_clip(&clip), Err("Kesit zamanı geçersiz."));
    }

    #[test]
    fn test_validate_clip_invalid_infinite() {
        let clip = ClipSpec {
            start_sec: 0.0,
            end_sec: f64::INFINITY,
            chapter_title: None,
        };
        assert_eq!(validate_clip(&clip), Err("Kesit zamanı geçersiz."));
    }

    #[test]
    fn test_resolve_jobs_defaults_and_clamps() {
        assert_eq!(resolve_jobs(None), 4);
        assert_eq!(resolve_jobs(Some(0)), 1);
        assert_eq!(resolve_jobs(Some(1)), 1);
        assert_eq!(resolve_jobs(Some(2)), 2);
        assert_eq!(resolve_jobs(Some(4)), 4);
        assert_eq!(resolve_jobs(Some(8)), 8);
        assert_eq!(resolve_jobs(Some(16)), 16);
        assert_eq!(resolve_jobs(Some(64)), 16);
    }

    #[test]
    fn test_incoming_message_parses_jobs_variants() {
        let omitted: IncomingMessage = serde_json::from_str(
            r#"{"action":"download","jobId":"job-1","url":"https://www.youtube.com/watch?v=jNQXAC9IVRw"}"#,
        )
        .expect("parse without jobs");
        assert_eq!(resolve_jobs(omitted.jobs), 4);

        let explicit: IncomingMessage = serde_json::from_str(
            r#"{"action":"download","jobId":"job-2","jobs":8,"url":"https://www.youtube.com/watch?v=jNQXAC9IVRw"}"#,
        )
        .expect("parse jobs=8");
        assert_eq!(explicit.jobs, Some(8));
        assert_eq!(resolve_jobs(explicit.jobs), 8);

        let zero: IncomingMessage =
            serde_json::from_str(r#"{"action":"download","jobs":0}"#).expect("parse jobs=0");
        assert_eq!(resolve_jobs(zero.jobs), 1);

        let oversized: IncomingMessage =
            serde_json::from_str(r#"{"action":"download","jobs":64}"#).expect("parse jobs=64");
        assert_eq!(resolve_jobs(oversized.jobs), 16);

        let null_jobs: IncomingMessage =
            serde_json::from_str(r#"{"action":"download","jobs":null}"#).expect("parse jobs=null");
        assert_eq!(resolve_jobs(null_jobs.jobs), 4);
    }

    #[test]
    fn test_is_allowed_youtube_url_accepts_all_yt_forms_and_rejects_invalid() {
        assert!(is_allowed_youtube_url(
            "https://www.youtube.com/watch?v=jNQXAC9IVRw"
        ));
        assert!(is_allowed_youtube_url(
            "https://www.youtube.com/watch?v=jNQXAC9IVRw&t=12s#frag"
        ));
        assert!(is_allowed_youtube_url(
            "https://m.youtube.com/watch?v=jNQXAC9IVRw"
        ));
        assert!(is_allowed_youtube_url(
            "https://music.youtube.com/watch?v=jNQXAC9IVRw"
        ));
        assert!(is_allowed_youtube_url(
            "https://www.youtube.com/playlist?list=PL1234567890"
        ));
        assert!(is_allowed_youtube_url(
            "https://music.youtube.com/playlist?list=PL1234567890"
        ));
        assert!(is_allowed_youtube_url(
            "https://www.youtube.com/shorts/jNQXAC9IVRw"
        ));
        assert!(is_allowed_youtube_url(
            "https://www.youtube.com/live/jNQXAC9IVRw"
        ));
        assert!(is_allowed_youtube_url("https://youtu.be/jNQXAC9IVRw"));

        assert!(!is_allowed_youtube_url(""));
        assert!(!is_allowed_youtube_url(
            "http://www.youtube.com/watch?v=jNQXAC9IVRw"
        ));
        assert!(!is_allowed_youtube_url("https://evil.example/watch?v=123"));
        assert!(!is_allowed_youtube_url(
            "https://www.youtube.com/playlist?list=bad value"
        ));
        assert!(!is_allowed_youtube_url(
            "https://www.youtube.com/watch?v=abc def"
        ));
        let over_limit = format!("https://www.youtube.com/watch?v={}", "a".repeat(2040));
        assert!(!is_allowed_youtube_url(&over_limit));
    }

    #[test]
    fn test_playlist_url_requires_a_nonempty_playlist_id() {
        assert!(has_playlist_id(
            "https://www.youtube.com/playlist?list=PL123_abc-"
        ));
        assert!(has_playlist_id(
            "https://www.youtube.com/watch?v=jNQXAC9IVRw&list=PL123"
        ));
        assert!(!has_playlist_id("https://www.youtube.com/playlist?list="));
        assert!(!has_playlist_id(
            "https://www.youtube.com/playlist?notlist=PL123"
        ));
        assert!(!has_playlist_id(
            "https://www.youtube.com/playlist?list=bad%20id"
        ));
    }

    #[test]
    fn test_is_valid_job_id_cases() {
        assert!(is_valid_job_id("550e8400-e29b-41d4-a716-446655440000"));
        assert!(is_valid_job_id("job123"));

        assert!(!is_valid_job_id(""));
        assert!(!is_valid_job_id("../escape"));
        assert!(!is_valid_job_id("job_with_underscore"));
        assert!(!is_valid_job_id(&"a".repeat(65)));
    }

    #[test]
    fn test_quality_tag_and_bitrate_mapping() {
        assert_eq!(quality_tag("MP3", "320kbps"), "320kbps");
        assert_eq!(quality_tag("MP3", "256kbps"), "256kbps");
        assert_eq!(quality_tag("MP3", "192kbps"), "192kbps");
        assert_eq!(quality_tag("MP3", "128kbps"), "128kbps");
        assert_eq!(quality_tag("MP3", "vbr"), "VBR");
        assert_eq!(quality_tag("M4A", "original"), "M4A");
        assert_eq!(quality_tag("WAV", "original"), "WAV");
        assert_eq!(quality_tag("Video", ""), "En iyi");
        assert_eq!(quality_tag("Video", "best"), "En iyi");
        assert_eq!(quality_tag("Video", "2160p"), "2160p");

        assert_eq!(normalize_mp3_bitrate_arg("320kbps"), "320k");
        assert_eq!(normalize_mp3_bitrate_arg("vbr"), "vbr");
        assert_eq!(normalize_mp3_bitrate_arg("128kbps"), "128k");
        assert_eq!(resolve_video_format_spec("2160p"), "2160p");
        assert_eq!(resolve_video_format_spec("itag-137"), "itag-137");
    }

    fn encode_frame(bytes: &[u8]) -> Vec<u8> {
        let mut frame = (bytes.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(bytes);
        frame
    }

    fn decode_frames(raw: &[u8]) -> Vec<Value> {
        let mut cursor = io::Cursor::new(raw);
        let mut out = Vec::new();
        while let Ok(Some(bytes)) = read_native_frame(&mut cursor) {
            let val: Value = serde_json::from_slice(&bytes).expect("valid JSON frame");
            out.push(val);
        }
        out
    }

    #[test]
    fn test_native_framing_round_trip_ping_invalid_json_and_unknown_action() {
        let mut input = Vec::new();
        input.extend_from_slice(&encode_frame(br#"{"action":"ping"}"#));
        input.extend_from_slice(&encode_frame(b"{not-valid-json"));
        input.extend_from_slice(&encode_frame(
            br#"{"action":"unknown_op","jobId":"job-99"}"#,
        ));

        let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let mut download_calls = 0usize;
        process_native_stream_sync(io::Cursor::new(input), out_buf.clone(), |_, _| {
            download_calls += 1;
        });
        assert_eq!(download_calls, 0);

        let raw_out = out_buf.lock().expect("lock output").clone();
        let responses = decode_frames(&raw_out);
        assert_eq!(responses.len(), 3);

        assert_eq!(responses[0]["ok"], json!(true));
        assert_eq!(responses[0]["version"], json!("2.2.0"));
        assert_eq!(responses[0]["engine"], json!("ruvid+ruvic-rust"));

        assert_eq!(responses[1]["ok"], json!(false));
        assert_eq!(responses[1]["done"], json!(true));

        assert_eq!(responses[2]["ok"], json!(false));
        assert_eq!(responses[2]["done"], json!(true));
        assert_eq!(responses[2]["jobId"], json!("job-99"));
    }

    #[test]
    fn test_native_framing_stops_on_zero_and_oversized_frames() {
        let zero_frame = 0u32.to_le_bytes().to_vec();
        assert!(
            read_native_frame(&mut io::Cursor::new(zero_frame))
                .expect("read zero frame")
                .is_none()
        );

        let oversized_frame = ((MAX_MESSAGE_BYTES as u32) + 1).to_le_bytes().to_vec();
        assert!(
            read_native_frame(&mut io::Cursor::new(oversized_frame))
                .expect("read oversized frame")
                .is_none()
        );
    }

    struct TempTestDir {
        path: PathBuf,
    }

    impl TempTestDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ruvi_native_host_test_{prefix}_{}_{}",
                std::process::id(),
                n
            ));
            let _ = std::fs::create_dir_all(&path);
            Self { path }
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[tokio::test]
    async fn test_handle_download_job_end_to_end_parallel_jobs_range_mock() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let payload: Vec<u8> = (0..(128 * 1024))
            .map(|i| ((i * 31 + 7) % 251) as u8)
            .collect();
        let range_requests = Arc::new(AtomicUsize::new(0));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local mock server");
        let addr = listener.local_addr().expect("local addr");
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        let html = format!(
            r#"<!doctype html>
<html>
<head><title>Mock NativeHost Video</title></head>
<body>
<script>
var ytInitialPlayerResponse = {{
  "playabilityStatus": {{ "status": "OK" }},
  "videoDetails": {{
    "videoId": "MOCKJOBS01",
    "title": "NativeHost Parallel Jobs Test"
  }},
  "streamingData": {{
    "formats": [
      {{
        "itag": 22,
        "url": "{base}/media/720.mp4",
        "mimeType": "video/mp4; codecs=\"avc1.64001F, mp4a.40.2\"",
        "width": 1280,
        "height": 720,
        "bitrate": 1500000,
        "fps": 30,
        "contentLength": "{len}"
      }}
    ]
  }}
}};
</script>
</body>
</html>"#,
            base = base_url,
            len = payload.len()
        );

        let server_payload = Arc::new(payload.clone());
        let server_html = Arc::new(html);
        let server_ranges = Arc::clone(&range_requests);

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let payload = Arc::clone(&server_payload);
                let html = Arc::clone(&server_html);
                let ranges = Arc::clone(&server_ranges);
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(2048);
                    let mut tmp = [0u8; 1024];
                    loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }

                    let req_text = String::from_utf8_lossy(&buf);
                    let mut lines = req_text.lines();
                    let first_line = lines.next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");

                    let mut range_hdr: Option<String> = None;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("range")
                        {
                            range_hdr = Some(v.trim().to_string());
                        }
                    }

                    if path.starts_with("/watch") {
                        let body = html.as_bytes();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        if method != "HEAD" {
                            let _ = stream.write_all(body).await;
                        }
                        return;
                    }

                    if path.starts_with("/media/720.mp4") {
                        let total = payload.len();
                        if let Some(r) = range_hdr
                            && let Some(spec) = r.strip_prefix("bytes=")
                            && let Some((s_str, e_str)) = spec.split_once('-')
                            && let Ok(start) = s_str.trim().parse::<usize>()
                        {
                            let end = e_str
                                .trim()
                                .parse::<usize>()
                                .unwrap_or(total - 1)
                                .min(total - 1);
                            if start <= end && end < total {
                                ranges.fetch_add(1, Ordering::Relaxed);
                                let slice = &payload[start..=end];
                                let resp = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    start,
                                    end,
                                    total,
                                    slice.len()
                                );
                                let _ = stream.write_all(resp.as_bytes()).await;
                                if method != "HEAD" {
                                    let _ = stream.write_all(slice).await;
                                }
                                return;
                            }
                        }

                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            total
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        if method != "HEAD" {
                            let _ = stream.write_all(&payload).await;
                        }
                    }
                });
            }
        });

        let tmp = TempTestDir::new("mock_jobs8");
        let cfg = HostRuntimeConfig {
            download_dir: tmp.path.join("downloads"),
            staging_dir: tmp.path.join("staging"),
            allow_private_net: true,
            allow_local_test_url: true,
        };

        let msg = IncomingMessage {
            action: "download".to_string(),
            job_id: "job-parallel-8".to_string(),
            media_type: "Video".to_string(),
            quality: "720p".to_string(),
            url: format!("{base_url}/watch?v=MOCKJOBS01"),
            file_path: String::new(),
            jobs: Some(8),
            clip: None,
            channel: String::new(),
            title: String::new(),
            version: String::new(),
            audio_lang: String::new(),
            ..Default::default()
        };

        let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        handle_download_job_with_config(msg, out_buf.clone(), cfg.clone()).await;
        server_task.abort();

        let raw_out = out_buf.lock().expect("lock out").clone();
        let frames = decode_frames(&raw_out);
        assert!(
            frames.len() >= 2,
            "expected initial progress and completion frames, got: {frames:?}"
        );

        assert_eq!(frames[0]["jobs"], json!(8));
        assert!(
            frames[0]["status"]
                .as_str()
                .unwrap_or("")
                .contains("Hız x8"),
            "expected status to contain Hız x8, got: {}",
            frames[0]["status"]
        );

        let final_frame = frames.last().expect("final frame");
        assert_eq!(final_frame["done"], json!(true));
        assert_eq!(final_frame["ok"], json!(true));
        assert_eq!(final_frame["percent"], json!(100));
        assert_eq!(final_frame["jobs"], json!(8));
        assert_eq!(final_frame["fileSize"], json!(payload.len() as u64));

        let file_path = PathBuf::from(
            final_frame["filePath"]
                .as_str()
                .expect("filePath in final frame"),
        );
        assert!(file_path.starts_with(&cfg.download_dir));
        let downloaded = std::fs::read(&file_path).expect("read downloaded file");
        assert_eq!(downloaded, payload);

        assert!(
            range_requests.load(Ordering::Relaxed) >= 8,
            "expected multiple HTTP Range requests for --jobs 8, got {}",
            range_requests.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn test_ping_emits_host_version() {
        let input = encode_frame(br#"{"action":"ping"}"#);
        let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        process_native_stream_sync(io::Cursor::new(input), out_buf.clone(), |_, _| {});
        let raw_out = out_buf.lock().expect("lock").clone();
        let responses = decode_frames(&raw_out);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["ok"], json!(true));
        assert_eq!(responses[0]["version"], json!("2.2.0"));
        assert_eq!(
            responses[0]["hostVersion"],
            json!(env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn test_redact_query_secrets_handles_multiple_params_and_redacted_prefix() {
        let input = "HTTP 403 for https://rr5.googlevideo.com/videoplayback?itag=140&sig=REDACTED&lsig=SECRET_L&token=TOK9&cookie=CK1&expire=1764140000&ip=203.0.113.42&c=ANDROID";
        let redacted = redact_query_secrets(input);
        assert!(redacted.contains("itag=140"));
        assert!(redacted.contains("c=ANDROID"));
        assert!(redacted.contains("sig=REDACTED"));
        assert!(redacted.contains("lsig=REDACTED"));
        assert!(redacted.contains("token=REDACTED"));
        assert!(redacted.contains("cookie=REDACTED"));
        assert!(redacted.contains("expire=REDACTED"));
        assert!(redacted.contains("ip=REDACTED"));
        assert!(!redacted.contains("SECRET_L"));
        assert!(!redacted.contains("TOK9"));
        assert!(!redacted.contains("CK1"));
        assert!(!redacted.contains("1764140000"));
        assert!(!redacted.contains("203.0.113.42"));
    }

    #[test]
    fn test_native_progress_sink_clamps_regression_and_unknown_total_smooth() {
        let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let max_percent = Arc::new(AtomicU64::new(10));

        // Unknown total smoothness: never hardcodes 35% and is monotonic across byte increments
        let p0 = advance_monotonic_percent(&max_percent, smooth_unknown_total_percent(0));
        let p1 = advance_monotonic_percent(&max_percent, smooth_unknown_total_percent(1_048_576));
        let p2 = advance_monotonic_percent(&max_percent, smooth_unknown_total_percent(12_000_000));
        assert!((12..35).contains(&p0));
        assert!(p1 >= p0 && p1 < 35);
        assert!(p2 >= p1 && p2 <= 75);

        // Simulate NativeProgressSink receiving ~97%, then ruvic's post-decode 0.75 (95%), then finished (98%)
        let sink = NativeProgressSink {
            out: Arc::clone(&out_buf),
            job_id: "job-clamp".to_string(),
            total_duration_us: Some(10_000_000),
            label: "MP3",
            max_percent: Arc::clone(&max_percent),
            terminal_emitted: Arc::new(AtomicBool::new(false)),
        };
        sink.on_progress(ProgressUpdate {
            out_time_us: Some(9_500_000),
            fps: None,
            speed: Some("1x".to_string()),
            finished: false,
        });
        sink.on_progress(ProgressUpdate {
            out_time_us: Some(7_500_000),
            fps: None,
            speed: Some("native".to_string()),
            finished: false,
        });
        sink.on_progress(ProgressUpdate {
            out_time_us: Some(10_000_000),
            fps: None,
            speed: Some("native-audio".to_string()),
            finished: true,
        });

        let raw_out = out_buf.lock().expect("lock").clone();
        let frames = decode_frames(&raw_out);
        let pcts: Vec<u64> = frames
            .iter()
            .filter_map(|f| f["percent"].as_u64())
            .collect();
        assert_eq!(pcts, vec![97, 97, 98]);
        assert_eq!(frames[0]["stage"], json!("ruvic_convert"));
    }

    #[tokio::test]
    async fn test_handle_download_job_emits_monotonic_percent_and_redacted_stages() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let fallback_payload: Vec<u8> = (0..(64 * 1024)).map(|i| (i % 241) as u8).collect();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local mock server");
        let addr = listener.local_addr().expect("local addr");
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        let html = format!(
            r#"<!doctype html><html><head><title>Stage Telemetry Test</title></head><body><script>
var ytInitialPlayerResponse = {{
  "playabilityStatus": {{ "status": "OK" }},
  "videoDetails": {{ "videoId": "STAGE01", "title": "Stage Telemetry Test" }},
  "streamingData": {{
    "formats": [{{
      "itag": 18,
      "url": "{base}/media/fb18.mp4?expire=1764140000&ip=203.0.113.42&sig=OK_SECRET",
      "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
      "width": 640,
      "height": 360,
      "bitrate": 500000,
      "contentLength": "{len}"
    }}],
    "adaptiveFormats": [{{
      "itag": 140,
      "url": "{base}/media/forbid140.m4a?expire=1764140000&ip=203.0.113.42&sig=SECRET_SIG&lsig=SECRET_LSIG&token=SECRET_TOK",
      "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
      "bitrate": 128000,
      "contentLength": "32768"
    }}]
  }}
}};
</script></body></html>"#,
            base = base_url,
            len = fallback_payload.len()
        );

        let srv_payload = Arc::new(fallback_payload.clone());
        let srv_html = Arc::new(html);
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let payload = Arc::clone(&srv_payload);
                let html = Arc::clone(&srv_html);
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(2048);
                    let mut tmp = [0u8; 1024];
                    loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let req_text = String::from_utf8_lossy(&buf);
                    let path = req_text
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    if path.starts_with("/watch") {
                        let body = html.as_bytes();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.write_all(body).await;
                    } else if path.starts_with("/media/forbid140.m4a") {
                        let resp = "HTTP/1.1 403 Forbidden\r\nContent-Length: 9\r\nConnection: close\r\n\r\nForbidden";
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if path.starts_with("/media/fb18.mp4") {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.write_all(&payload).await;
                    }
                });
            }
        });

        let tmp = TempTestDir::new("stage_telemetry");
        let cfg = HostRuntimeConfig {
            download_dir: tmp.path.join("downloads"),
            staging_dir: tmp.path.join("staging"),
            allow_private_net: true,
            allow_local_test_url: true,
        };
        let msg = IncomingMessage {
            action: "download".to_string(),
            job_id: "job-stage-1".to_string(),
            media_type: "M4A".to_string(),
            quality: "original".to_string(),
            url: format!("{base_url}/watch?v=STAGE01"),
            file_path: String::new(),
            jobs: Some(2),
            clip: None,
            channel: String::new(),
            title: String::new(),
            version: String::new(),
            audio_lang: String::new(),
            ..Default::default()
        };

        let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        handle_download_job_with_config(msg, out_buf.clone(), cfg.clone()).await;
        server_task.abort();

        let raw_out = out_buf.lock().expect("lock").clone();
        let frames = decode_frames(&raw_out);
        assert!(
            frames.len() >= 4,
            "expected stage/progress frames: {frames:?}"
        );

        let pcts: Vec<u64> = frames
            .iter()
            .filter_map(|f| f["percent"].as_u64())
            .collect();
        for w in pcts.windows(2) {
            assert!(w[0] <= w[1], "NativeHost percent regressed: {pcts:?}");
        }
        assert_eq!(*pcts.first().unwrap(), 10);
        assert_eq!(*pcts.last().unwrap(), 100);

        let stages: Vec<&str> = frames.iter().filter_map(|f| f["stage"].as_str()).collect();
        assert!(stages.contains(&"resolve"));
        assert!(stages.contains(&"http_status"));
        assert!(stages.contains(&"fallback"));
        assert!(stages.contains(&"download"));
        assert!(stages.contains(&"done"));

        let serialized = String::from_utf8_lossy(&raw_out);
        assert!(!serialized.contains("SECRET_SIG"));
        assert!(!serialized.contains("SECRET_LSIG"));
        assert!(!serialized.contains("SECRET_TOK"));
        assert!(!serialized.contains("OK_SECRET"));
        assert!(!serialized.contains("1764140000"));
        assert!(!serialized.contains("203.0.113.42"));

        let final_frame = frames.last().unwrap();
        assert_eq!(final_frame["done"], json!(true));
        assert_eq!(final_frame["ok"], json!(true));
        assert_eq!(final_frame["hostVersion"], json!(env!("CARGO_PKG_VERSION")));
    }

    fn build_minimal_mp4_without_soun() -> Vec<u8> {
        fn wrap(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let len = (8 + body.len()) as u32;
            let mut out = Vec::with_capacity(8 + body.len());
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(tag);
            out.extend_from_slice(body);
            out
        }
        let mut ftyp_body = Vec::new();
        ftyp_body.extend_from_slice(b"isom");
        ftyp_body.extend_from_slice(&512u32.to_be_bytes());
        ftyp_body.extend_from_slice(b"isomiso2avc1mp41");
        let ftyp = wrap(b"ftyp", &ftyp_body);

        // Minimal mvhd v0 (100 bytes body)
        let mut mvhd_body = vec![0u8; 100];
        mvhd_body[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd_body[16..20].copy_from_slice(&1000u32.to_be_bytes());
        mvhd_body[20..24].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        mvhd_body[24..26].copy_from_slice(&0x0100u16.to_be_bytes());
        mvhd_body[96..100].copy_from_slice(&2u32.to_be_bytes());
        let mvhd = wrap(b"mvhd", &mvhd_body);

        // Minimal vide hdlr box inside mdia inside trak (no soun track!)
        let mut hdlr_body = vec![0u8; 25];
        hdlr_body[8..12].copy_from_slice(b"vide");
        let hdlr = wrap(b"hdlr", &hdlr_body);
        let mdia = wrap(b"mdia", &hdlr);
        let trak = wrap(b"trak", &mdia);

        let mut moov_body = mvhd;
        moov_body.extend_from_slice(&trak);
        let moov = wrap(b"moov", &moov_body);
        let mdat = wrap(b"mdat", b"VIDEO_ONLY_PAYLOAD_NO_SOUN");

        let mut out = ftyp;
        out.extend_from_slice(&moov);
        out.extend_from_slice(&mdat);
        out
    }

    async fn spawn_container_fallback_mock(
        mp4_payload: Vec<u8>,
        ts_payload: Vec<u8>,
        hls_only: bool,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local mock server");
        let addr = listener.local_addr().expect("local addr");
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        let html = if hls_only {
            format!(
                r#"<!doctype html><html><head><title>HLS Fallback Test</title></head><body><script>
var ytInitialPlayerResponse = {{
  "playabilityStatus": {{ "status": "OK" }},
  "videoDetails": {{ "videoId": "HLSFB01", "title": "HLS Fallback Test" }},
  "streamingData": {{
    "formats": [{{
      "itag": 18,
      "url": "{base}/media/forbid18.mp4?sig=SECRET_18",
      "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
      "width": 640,
      "height": 360,
      "bitrate": 500000,
      "contentLength": "32768"
    }}],
    "adaptiveFormats": [{{
      "itag": 140,
      "url": "{base}/media/forbid140.m4a?sig=SECRET_140",
      "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
      "bitrate": 128000,
      "contentLength": "32768"
    }}],
    "hlsManifestUrl": "{base}/hls/master.m3u8?sig=SECRET_HLS"
  }}
}};
</script></body></html>"#,
                base = base_url
            )
        } else {
            format!(
                r#"<!doctype html><html><head><title>No Soun MP4 Test</title></head><body><script>
var ytInitialPlayerResponse = {{
  "playabilityStatus": {{ "status": "OK" }},
  "videoDetails": {{ "videoId": "NOSOUN1", "title": "No Soun MP4 Test" }},
  "streamingData": {{
    "formats": [{{
      "itag": 18,
      "url": "{base}/media/nosoun18.mp4",
      "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
      "width": 640,
      "height": 360,
      "bitrate": 500000,
      "contentLength": "{len}"
    }}],
    "adaptiveFormats": [{{
      "itag": 140,
      "url": "{base}/media/forbid140.m4a?sig=SECRET_140",
      "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
      "bitrate": 128000,
      "contentLength": "32768"
    }}]
  }}
}};
</script></body></html>"#,
                base = base_url,
                len = mp4_payload.len()
            )
        };

        let m3u8 = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\n{base_url}/hls/seg0.ts?sig=SECRET_SEG\n#EXT-X-ENDLIST\n"
        );

        let srv_mp4 = Arc::new(mp4_payload);
        let srv_ts = Arc::new(ts_payload);
        let srv_html = Arc::new(html);
        let srv_m3u8 = Arc::new(m3u8);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mp4 = Arc::clone(&srv_mp4);
                let ts = Arc::clone(&srv_ts);
                let html = Arc::clone(&srv_html);
                let m3u8 = Arc::clone(&srv_m3u8);
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(2048);
                    let mut tmp = [0u8; 1024];
                    loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let req_text = String::from_utf8_lossy(&buf);
                    let path = req_text
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    if path.starts_with("/watch") {
                        let body = html.as_bytes();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.write_all(body).await;
                    } else if path.starts_with("/media/forbid") {
                        let resp = "HTTP/1.1 403 Forbidden\r\nContent-Length: 9\r\nConnection: close\r\n\r\nForbidden";
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if path.starts_with("/media/nosoun18.mp4") {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            mp4.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.write_all(&mp4).await;
                    } else if path.starts_with("/hls/master.m3u8") {
                        let body = m3u8.as_bytes();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.write_all(body).await;
                    } else if path.starts_with("/hls/seg0.ts") {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            ts.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.write_all(&ts).await;
                    }
                });
            }
        });
        (base_url, handle)
    }

    #[tokio::test]
    async fn test_aac_fallback_on_mp4_without_soun_preserves_mp4() {
        let mp4_bytes = build_minimal_mp4_without_soun();
        let (base_url, server_task) =
            spawn_container_fallback_mock(mp4_bytes.clone(), Vec::new(), false).await;

        let tmp = TempTestDir::new("aac_no_soun");
        let cfg = HostRuntimeConfig {
            download_dir: tmp.path.join("downloads"),
            staging_dir: tmp.path.join("staging"),
            allow_private_net: true,
            allow_local_test_url: true,
        };
        let msg = IncomingMessage {
            action: "download".to_string(),
            job_id: "job-aac-nosoun".to_string(),
            media_type: "AAC".to_string(),
            quality: "original".to_string(),
            url: format!("{base_url}/watch?v=NOSOUN1"),
            file_path: String::new(),
            jobs: Some(1),
            clip: None,
            channel: String::new(),
            title: String::new(),
            version: String::new(),
            audio_lang: String::new(),
            ..Default::default()
        };

        let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        handle_download_job_with_config(msg, out_buf.clone(), cfg.clone()).await;
        server_task.abort();

        let raw_out = out_buf.lock().expect("lock").clone();
        let frames = decode_frames(&raw_out);
        let final_frame = frames.last().expect("final frame");
        assert_eq!(final_frame["done"], json!(true), "{frames:?}");
        assert_eq!(final_frame["ok"], json!(true), "{frames:?}");
        assert_eq!(final_frame["percent"], json!(100));

        let file_name = final_frame["fileName"].as_str().unwrap_or("");
        assert!(
            file_name.ends_with(".mp4"),
            "AAC fallback on MP4 without soun must preserve .mp4, got {file_name}"
        );
        let file_path = PathBuf::from(final_frame["filePath"].as_str().unwrap());
        let saved = std::fs::read(&file_path).unwrap();
        assert_eq!(&saved[4..8], b"ftyp");
        assert!(
            saved
                .windows(b"VIDEO_ONLY_PAYLOAD_NO_SOUN".len())
                .any(|w| w == b"VIDEO_ONLY_PAYLOAD_NO_SOUN"),
            "preserved MP4 must retain original mdat payload"
        );
        assert!(
            frames.iter().any(|f| {
                f["stage"] == json!("fallback")
                    && f["stageDetail"]
                        .as_str()
                        .unwrap_or("")
                        .contains("without demuxable AAC table")
            }),
            "expected fallback stage notice for missing soun table: {frames:?}"
        );
    }

    #[tokio::test]
    async fn test_m4a_fallback_on_yt_hls_ts_preserves_ts_extension() {
        let mut ts_bytes = vec![0u8; 188 * 2];
        ts_bytes[0] = 0x47;
        ts_bytes[188] = 0x47;
        let (base_url, server_task) =
            spawn_container_fallback_mock(Vec::new(), ts_bytes.clone(), true).await;

        let tmp = TempTestDir::new("m4a_hls_ts");
        let cfg = HostRuntimeConfig {
            download_dir: tmp.path.join("downloads"),
            staging_dir: tmp.path.join("staging"),
            allow_private_net: true,
            allow_local_test_url: true,
        };
        let msg = IncomingMessage {
            action: "download".to_string(),
            job_id: "job-m4a-ts".to_string(),
            media_type: "M4A".to_string(),
            quality: "original".to_string(),
            url: format!("{base_url}/watch?v=HLSFB01"),
            file_path: String::new(),
            jobs: Some(1),
            clip: None,
            channel: String::new(),
            title: String::new(),
            version: String::new(),
            audio_lang: String::new(),
            ..Default::default()
        };

        let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        handle_download_job_with_config(msg, out_buf.clone(), cfg.clone()).await;
        server_task.abort();

        let raw_out = out_buf.lock().expect("lock").clone();
        let frames = decode_frames(&raw_out);
        let final_frame = frames.last().expect("final frame");
        assert_eq!(final_frame["done"], json!(true), "{frames:?}");
        assert_eq!(final_frame["ok"], json!(true), "{frames:?}");
        assert_eq!(final_frame["percent"], json!(100));

        let file_name = final_frame["fileName"].as_str().unwrap_or("");
        assert!(
            file_name.ends_with(".ts"),
            "M4A fallback on yt-hls must preserve .ts (never misname as .m4a), got {file_name}"
        );
        let file_path = PathBuf::from(final_frame["filePath"].as_str().unwrap());
        assert_eq!(std::fs::read(&file_path).unwrap(), ts_bytes);
        assert!(
            !frames.iter().any(|f| f["stage"] == json!("metadata")),
            "must NOT attempt fMP4 metadata injection on .ts: {frames:?}"
        );
    }

    #[tokio::test]
    async fn test_mp3_and_wav_on_yt_hls_ts_return_clean_redacted_error() {
        let mut ts_bytes = vec![0u8; 188 * 2];
        ts_bytes[0] = 0x47;
        ts_bytes[188] = 0x47;
        let (base_url, server_task) =
            spawn_container_fallback_mock(Vec::new(), ts_bytes, true).await;

        for media_type in ["MP3", "WAV"] {
            let tmp = TempTestDir::new(&format!("hls_err_{media_type}"));
            let cfg = HostRuntimeConfig {
                download_dir: tmp.path.join("downloads"),
                staging_dir: tmp.path.join("staging"),
                allow_private_net: true,
                allow_local_test_url: true,
            };
            let msg = IncomingMessage {
                action: "download".to_string(),
                job_id: format!("job-hls-err-{media_type}"),
                media_type: media_type.to_string(),
                quality: "320kbps".to_string(),
                url: format!("{base_url}/watch?v=HLSFB01"),
                file_path: String::new(),
                jobs: Some(1),
                clip: None,
                channel: String::new(),
                title: String::new(),
                version: String::new(),
                audio_lang: String::new(),
                ..Default::default()
            };

            let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
            handle_download_job_with_config(msg, out_buf.clone(), cfg.clone()).await;

            let raw_out = out_buf.lock().expect("lock").clone();
            let frames = decode_frames(&raw_out);
            let final_frame = frames.last().expect("final frame");
            assert_eq!(final_frame["done"], json!(true), "{frames:?}");
            assert_eq!(final_frame["ok"], json!(false), "{frames:?}");
            assert_eq!(final_frame["percent"], json!(0), "{frames:?}");
            assert_eq!(final_frame["stage"], json!("error"), "{frames:?}");
            let err_str = final_frame["error"].as_str().unwrap_or("");
            assert!(
                err_str.contains("HLS (.ts)"),
                "expected clear HLS (.ts) unsupported error for {media_type}, got: {err_str}"
            );
            let serialized = String::from_utf8_lossy(&raw_out);
            assert!(!serialized.contains("SECRET_140"));
            assert!(!serialized.contains("SECRET_18"));
            assert!(!serialized.contains("SECRET_HLS"));
            assert!(!serialized.contains("SECRET_SEG"));
            assert!(
                !cfg.staging_dir
                    .join(format!("job-hls-err-{media_type}"))
                    .exists(),
                "staging dir should be cleaned up"
            );
        }
        server_task.abort();
    }

    #[test]
    fn test_is_allowed_request_url_ssrf_and_schemes() {
        assert!(is_allowed_request_url(
            "https://cdn.example.com/media/video.mp4?token=1",
            false
        ));
        assert!(is_allowed_request_url(
            "http://example.org/hls/master.m3u8",
            false
        ));
        assert!(is_allowed_request_url(
            "https://www.youtube.com/watch?v=jNQXAC9IVRw",
            false
        ));

        // Blocked schemes, whitespace, control chars, length limit
        assert!(!is_allowed_request_url("", false));
        assert!(!is_allowed_request_url("file:///C:/Windows/win.ini", false));
        assert!(!is_allowed_request_url("ftp://example.com/a.mp4", false));
        assert!(!is_allowed_request_url("javascript:alert(1)", false));
        assert!(!is_allowed_request_url(
            "blob:https://example.com/123",
            false
        ));
        assert!(!is_allowed_request_url(
            "data:text/plain;base64,SGk=",
            false
        ));
        assert!(!is_allowed_request_url(
            "https://example.com/bad url.mp4",
            false
        ));
        assert!(!is_allowed_request_url(
            "https://example.com/bad\r\n.mp4",
            false
        ));
        let over_8k = format!("https://example.com/{}", "a".repeat(8200));
        assert!(!is_allowed_request_url(&over_8k, false));

        // SSRF targets blocked in production, local test URLs allowed when allow_local_test_url == true
        for local_url in [
            "http://127.0.0.1:8080/video.mp4",
            "http://localhost:3000/master.m3u8",
            "http://[::1]:8080/video.mp4",
        ] {
            assert!(!is_allowed_request_url(local_url, false), "{local_url}");
            assert!(is_allowed_request_url(local_url, true), "{local_url}");
        }
        for private_url in [
            "http://10.0.0.1/secret.mp4",
            "http://192.168.1.50/secret.mp4",
            "http://169.254.169.254/latest/meta-data/",
        ] {
            assert!(!is_allowed_request_url(private_url, false), "{private_url}");
        }
    }

    #[test]
    fn test_host_runtime_config_from_env_overrides() {
        let def = HostRuntimeConfig::default();
        assert!(!def.allow_local_test_url);
        assert!(!def.allow_private_net);

        static ENV_LOCK: Mutex<()> = Mutex::new(());
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prev_allow = std::env::var_os("RUVI_NATIVE_HOST_ALLOW_LOCAL");
        let prev_dl = std::env::var_os("RUVI_NATIVE_HOST_DOWNLOAD_DIR");
        let prev_st = std::env::var_os("RUVI_NATIVE_HOST_STAGING_DIR");

        unsafe {
            std::env::set_var("RUVI_NATIVE_HOST_ALLOW_LOCAL", "1");
            std::env::set_var(
                "RUVI_NATIVE_HOST_DOWNLOAD_DIR",
                "C:\\temp\\ruvi_dl_override",
            );
            std::env::set_var("RUVI_NATIVE_HOST_STAGING_DIR", "C:\\temp\\ruvi_st_override");
        }
        let overridden = HostRuntimeConfig::from_env();
        assert!(overridden.allow_local_test_url);
        assert!(overridden.allow_private_net);
        assert_eq!(
            overridden.download_dir,
            PathBuf::from("C:\\temp\\ruvi_dl_override")
        );
        assert_eq!(
            overridden.staging_dir,
            PathBuf::from("C:\\temp\\ruvi_st_override")
        );

        unsafe {
            match prev_allow {
                Some(v) => std::env::set_var("RUVI_NATIVE_HOST_ALLOW_LOCAL", v),
                None => std::env::remove_var("RUVI_NATIVE_HOST_ALLOW_LOCAL"),
            }
            match prev_dl {
                Some(v) => std::env::set_var("RUVI_NATIVE_HOST_DOWNLOAD_DIR", v),
                None => std::env::remove_var("RUVI_NATIVE_HOST_DOWNLOAD_DIR"),
            }
            match prev_st {
                Some(v) => std::env::set_var("RUVI_NATIVE_HOST_STAGING_DIR", v),
                None => std::env::remove_var("RUVI_NATIVE_HOST_STAGING_DIR"),
            }
        }
    }

    #[test]
    fn test_ping_emits_capabilities_and_version() {
        let input = encode_frame(br#"{"action":"ping"}"#);
        let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        process_native_stream_sync(io::Cursor::new(input), out_buf.clone(), |_, _| {});
        let raw_out = out_buf.lock().expect("lock").clone();
        let responses = decode_frames(&raw_out);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["version"], json!("2.2.0"));
        let caps = responses[0]["capabilities"]
            .as_array()
            .expect("capabilities array");
        for expected in [
            "youtube", "http", "hls", "dash", "mp3", "m4a", "wav", "aac", "opus", "subtitle",
            "trim", "cancel",
        ] {
            assert!(
                caps.iter().any(|c| c == expected),
                "missing capability {expected}"
            );
        }
    }

    fn build_pcm_wav_fixture(sample_rate: u32, duration_ms: u32) -> Vec<u8> {
        let channels = 1u16;
        let bits = 16u16;
        let num_samples = (sample_rate * duration_ms) / 1000;
        let data_bytes = num_samples * u32::from(channels) * u32::from(bits / 8);
        let mut out = Vec::with_capacity(44 + data_bytes as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * u32::from(channels) * 2).to_le_bytes());
        out.extend_from_slice(&(channels * 2).to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..num_samples {
            let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32 / sample_rate as f32);
            let s = (phase.sin() * 12000.0) as i16;
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[tokio::test]
    async fn test_general_http_probe_download_wav_to_mp3_and_header_forwarding() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let wav_bytes = build_pcm_wav_fixture(44_100, 150);
        let mp4_bytes = build_minimal_mp4_without_soun();
        let captured_headers: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("addr");
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        let srv_wav = Arc::new(wav_bytes);
        let srv_mp4 = Arc::new(mp4_bytes.clone());
        let srv_hdrs = Arc::clone(&captured_headers);
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let wav = Arc::clone(&srv_wav);
                let mp4 = Arc::clone(&srv_mp4);
                let hdrs = Arc::clone(&srv_hdrs);
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(2048);
                    let mut tmp = [0u8; 1024];
                    loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let req_text = String::from_utf8_lossy(&buf).to_string();
                    let path = req_text
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    if let Ok(mut list) = hdrs.lock() {
                        list.push(req_text.clone());
                    }
                    if path.starts_with("/clip.mp4") {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            mp4.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.write_all(&mp4).await;
                    } else if path.starts_with("/tone.wav") {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            wav.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.write_all(&wav).await;
                    }
                });
            }
        });

        let tmp = TempTestDir::new("general_http");
        let cfg = HostRuntimeConfig {
            download_dir: tmp.path.join("downloads"),
            staging_dir: tmp.path.join("staging"),
            allow_private_net: true,
            allow_local_test_url: true,
        };

        // 1. General HTTP probe with Referer/Origin/User-Agent header forwarding
        let probe_out = Arc::new(Mutex::new(Vec::<u8>::new()));
        let probe_msg = IncomingMessage {
            action: "probe".to_string(),
            job_id: "probe-general-1".to_string(),
            url: format!("{base_url}/clip.mp4"),
            referer: format!("{base_url}/player.html"),
            origin: base_url.clone(),
            user_agent: "RuviE2EAgent/1.0\r\nInjected: bad".to_string(),
            ..Default::default()
        };
        handle_probe_job(probe_msg, probe_out.clone(), cfg.clone()).await;
        let probe_frames = decode_frames(&probe_out.lock().unwrap());
        assert_eq!(probe_frames.len(), 1);
        assert_eq!(probe_frames[0]["ok"], json!(true));
        assert_eq!(probe_frames[0]["sourceKind"], json!("direct"));
        assert_eq!(probe_frames[0]["defaultExt"], json!("mp4"));

        // Verify CR/LF injected UA was rejected while Referer & Origin were forwarded
        {
            let recorded = captured_headers.lock().unwrap().join("\n");
            let lower = recorded.to_ascii_lowercase();
            assert!(lower.contains(&format!("referer: {base_url}/player.html")));
            assert!(lower.contains(&format!("origin: {base_url}")));
            assert!(!lower.contains("injected: bad"));
        }

        // 2. General HTTP WAV -> MP3 conversion with clean UA + suggestedFilename title fallback
        let dl_out = Arc::new(Mutex::new(Vec::<u8>::new()));
        let dl_msg = IncomingMessage {
            action: "download".to_string(),
            job_id: "job-wav-mp3".to_string(),
            media_type: "MP3".to_string(),
            quality: "192kbps".to_string(),
            url: format!("{base_url}/tone.wav"),
            jobs: Some(1),
            referer: format!("{base_url}/audio.html"),
            origin: base_url.clone(),
            user_agent: "RuviCustomUA/2.8".to_string(),
            suggested_filename: "Synth Tone Demo.wav".to_string(),
            ..Default::default()
        };
        handle_download_job_with_config(dl_msg, dl_out.clone(), cfg.clone()).await;
        server_task.abort();

        let frames = decode_frames(&dl_out.lock().unwrap());
        let final_frame = frames.last().expect("final frame");
        assert_eq!(final_frame["done"], json!(true), "{frames:?}");
        assert_eq!(final_frame["ok"], json!(true), "{frames:?}");
        let file_name = final_frame["fileName"].as_str().unwrap_or("");
        assert!(
            file_name.ends_with(".mp3"),
            "expected .mp3, got {file_name}"
        );
        assert!(
            file_name.contains("192kbps"),
            "expected 192kbps tag in {file_name}"
        );
        let file_path = PathBuf::from(final_frame["filePath"].as_str().unwrap());
        let mp3_bytes = std::fs::read(&file_path).expect("read mp3");
        assert!(
            mp3_bytes.starts_with(b"ID3"),
            "expected ID3v2.3 header on converted MP3"
        );
        let recorded = captured_headers.lock().unwrap().join("\n");
        assert!(
            recorded.contains("RuviCustomUA/2.8"),
            "expected sanitized User-Agent forwarded on non-YouTube download"
        );
    }

    #[tokio::test]
    async fn test_incompatible_mp4_webm_container_guard_preserves_original() {
        let mut ts_bytes = vec![0x47u8; 188 * 2];
        ts_bytes[1..188].fill(0xAA);
        ts_bytes[189..376].fill(0xBB);
        let (base_url, server_task) =
            spawn_container_fallback_mock(Vec::new(), ts_bytes.clone(), true).await;

        let tmp = TempTestDir::new("compat_guard");
        let cfg = HostRuntimeConfig {
            download_dir: tmp.path.join("downloads"),
            staging_dir: tmp.path.join("staging"),
            allow_private_net: true,
            allow_local_test_url: true,
        };
        let msg = IncomingMessage {
            action: "download".to_string(),
            job_id: "job-mp4-guard-ts".to_string(),
            media_type: "MP4".to_string(),
            quality: "best".to_string(),
            url: format!("{base_url}/hls/master.m3u8"),
            jobs: Some(1),
            ..Default::default()
        };

        let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        handle_download_job_with_config(msg, out_buf.clone(), cfg.clone()).await;
        server_task.abort();

        let frames = decode_frames(&out_buf.lock().unwrap());
        let final_frame = frames.last().expect("final frame");
        assert_eq!(final_frame["done"], json!(true), "{frames:?}");
        assert_eq!(final_frame["ok"], json!(true), "{frames:?}");
        let file_name = final_frame["fileName"].as_str().unwrap_or("");
        assert!(
            file_name.ends_with(".ts"),
            "incompatible MP4 on .ts HLS must preserve .ts, got {file_name}"
        );
        let file_path = PathBuf::from(final_frame["filePath"].as_str().unwrap());
        assert_eq!(std::fs::read(&file_path).unwrap(), ts_bytes);
        assert!(
            frames.iter().any(|f| f["stage"] == json!("fallback")),
            "expected fallback stage notice: {frames:?}"
        );
    }

    #[tokio::test]
    async fn test_subtitle_download_general_vtt_and_ssrf_rejected() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let vtt_body = "WEBVTT\n\n00:00:00.000 --> 00:00:02.000\nMerhaba RuviTube\n";
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("addr");
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        let srv_vtt = vtt_body.to_string();
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let body = srv_vtt.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/vtt; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let tmp = TempTestDir::new("subtitle_dl");
        let cfg = HostRuntimeConfig {
            download_dir: tmp.path.join("downloads"),
            staging_dir: tmp.path.join("staging"),
            allow_private_net: true,
            allow_local_test_url: true,
        };

        let msg = IncomingMessage {
            action: "download".to_string(),
            job_id: "job-sub-vtt".to_string(),
            media_type: "SUBTITLE".to_string(),
            url: format!("{base_url}/subs/tr.vtt?v=2"),
            title: "Sample Caption".to_string(),
            ..Default::default()
        };
        let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        handle_download_job_with_config(msg, out_buf.clone(), cfg.clone()).await;
        server_task.abort();

        let frames = decode_frames(&out_buf.lock().unwrap());
        let final_frame = frames.last().expect("final frame");
        assert_eq!(final_frame["done"], json!(true), "{frames:?}");
        assert_eq!(final_frame["ok"], json!(true), "{frames:?}");
        let file_name = final_frame["fileName"].as_str().unwrap_or("");
        assert!(file_name.ends_with(".vtt"), "got {file_name}");
        let saved = std::fs::read_to_string(final_frame["filePath"].as_str().unwrap()).unwrap();
        assert_eq!(saved, vtt_body);

        // SSRF check when allow_local_test_url == false
        let prod_cfg = HostRuntimeConfig {
            download_dir: tmp.path.join("downloads"),
            staging_dir: tmp.path.join("staging"),
            allow_private_net: false,
            allow_local_test_url: false,
        };
        let blocked_out = Arc::new(Mutex::new(Vec::<u8>::new()));
        let blocked_msg = IncomingMessage {
            action: "download".to_string(),
            job_id: "job-ssrf-block".to_string(),
            media_type: "Original".to_string(),
            url: format!("{base_url}/subs/tr.vtt"),
            ..Default::default()
        };
        handle_download_job_with_config(blocked_msg, blocked_out.clone(), prod_cfg).await;
        let blocked_frames = decode_frames(&blocked_out.lock().unwrap());
        assert_eq!(blocked_frames.len(), 1);
        assert_eq!(blocked_frames[0]["ok"], json!(false));
        assert_eq!(blocked_frames[0]["done"], json!(true));
        assert_eq!(
            blocked_frames[0]["error"],
            json!("Geçersiz veya güvenlik politikasına aykırı medya adresi.")
        );
    }

    #[tokio::test]
    async fn test_cancel_emits_single_terminal_frame_and_cleans_staging() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind slow server");
        let addr = listener.local_addr().expect("addr");
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        let (started_tx, mut started_rx) = tokio::sync::mpsc::channel::<()>(4);
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let tx = started_tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let req = String::from_utf8_lossy(&buf);
                    let method = req.split_whitespace().next().unwrap_or("GET");
                    let resp = "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 10485760\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes()).await;
                    if method != "HEAD" {
                        let _ = stream.write_all(&vec![0x55u8; 1024]).await;
                        let _ = tx.send(()).await;
                        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    }
                });
            }
        });

        let tmp = TempTestDir::new("cancel_single_term");
        let cfg = HostRuntimeConfig {
            download_dir: tmp.path.join("downloads"),
            staging_dir: tmp.path.join("staging"),
            allow_private_net: true,
            allow_local_test_url: true,
        };

        let (pipe_reader, mut pipe_writer) = io::pipe().expect("os pipe");
        let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let stream_out = Arc::clone(&out_buf);
        let stream_cfg = cfg.clone();
        let host_task = tokio::spawn(async move {
            run_native_stream_async(pipe_reader, stream_out, stream_cfg).await;
        });

        let dl_json = serde_json::to_vec(&json!({
            "action": "download",
            "jobId": "job-cancel-1",
            "type": "Original",
            "url": format!("{base_url}/slow.mp4"),
            "jobs": 1
        }))
        .unwrap();
        pipe_writer.write_all(&encode_frame(&dl_json)).unwrap();
        pipe_writer.flush().unwrap();

        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), started_rx.recv()).await;

        let cancel_json = serde_json::to_vec(&json!({
            "action": "cancel",
            "jobId": "job-cancel-1"
        }))
        .unwrap();
        pipe_writer.write_all(&encode_frame(&cancel_json)).unwrap();
        pipe_writer.flush().unwrap();
        drop(pipe_writer);

        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), host_task)
            .await
            .expect("host task finishes promptly on cancel");
        server_task.abort();

        let frames = decode_frames(&out_buf.lock().unwrap());
        let done_frames: Vec<&Value> = frames
            .iter()
            .filter(|f| f["jobId"] == json!("job-cancel-1") && f["done"] == json!(true))
            .collect();
        assert_eq!(
            done_frames.len(),
            1,
            "must emit exactly one terminal done:true frame on cancel: {frames:?}"
        );
        assert_eq!(done_frames[0]["ok"], json!(false));
        assert_eq!(done_frames[0]["stage"], json!("cancelled"));
        assert!(
            !cfg.staging_dir.join("job-cancel-1").exists(),
            "staging dir must be cleaned up after cancellation"
        );
    }

    #[tokio::test]
    async fn test_consecutive_back_to_back_jobs_on_single_stream() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let mp4_bytes = build_minimal_mp4_without_soun();
        let wav_bytes = build_pcm_wav_fixture(44_100, 120);
        let vtt_bytes = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nLine 1\n".to_vec();

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind consecutive mock");
        let addr = listener.local_addr().expect("addr");
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        let srv_mp4 = Arc::new(mp4_bytes);
        let srv_wav = Arc::new(wav_bytes);
        let srv_vtt = Arc::new(vtt_bytes);
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mp4 = Arc::clone(&srv_mp4);
                let wav = Arc::clone(&srv_wav);
                let vtt = Arc::clone(&srv_vtt);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let req = String::from_utf8_lossy(&buf);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (ct, body): (&str, &[u8]) = if path.starts_with("/a.mp4") {
                        ("video/mp4", &mp4)
                    } else if path.starts_with("/b.wav") {
                        ("audio/wav", &wav)
                    } else {
                        ("text/vtt", &vtt)
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                });
            }
        });

        let tmp = TempTestDir::new("consecutive_jobs");
        let cfg = HostRuntimeConfig {
            download_dir: tmp.path.join("downloads"),
            staging_dir: tmp.path.join("staging"),
            allow_private_net: true,
            allow_local_test_url: true,
        };

        let mut input = Vec::new();
        for payload in [
            json!({
                "action": "download",
                "jobId": "seq-1",
                "type": "MP4",
                "quality": "best",
                "url": format!("{base_url}/a.mp4"),
                "jobs": 1
            }),
            json!({
                "action": "download",
                "jobId": "seq-2",
                "type": "MP3",
                "quality": "192kbps",
                "url": format!("{base_url}/b.wav"),
                "jobs": 1
            }),
            json!({
                "action": "download",
                "jobId": "seq-3",
                "type": "SUBTITLE",
                "url": format!("{base_url}/c.vtt"),
                "jobs": 1
            }),
        ] {
            input.extend_from_slice(&encode_frame(&serde_json::to_vec(&payload).unwrap()));
        }

        let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        run_native_stream_async(io::Cursor::new(input), out_buf.clone(), cfg.clone()).await;
        server_task.abort();

        let frames = decode_frames(&out_buf.lock().unwrap());
        for (job_id, ext) in [("seq-1", ".mp4"), ("seq-2", ".mp3"), ("seq-3", ".vtt")] {
            let done: Vec<&Value> = frames
                .iter()
                .filter(|f| f["jobId"] == json!(job_id) && f["done"] == json!(true))
                .collect();
            assert_eq!(
                done.len(),
                1,
                "expected 1 terminal frame for {job_id}: {frames:?}"
            );
            assert_eq!(done[0]["ok"], json!(true), "{job_id}: {frames:?}");
            assert_eq!(done[0]["percent"], json!(100));
            let fp = PathBuf::from(done[0]["filePath"].as_str().unwrap());
            assert!(fp.is_file(), "output missing for {job_id}: {fp:?}");
            assert!(
                fp.to_string_lossy().ends_with(ext),
                "expected {ext} for {job_id}, got {fp:?}"
            );
        }
    }
}

#[cfg(test)]
mod format_spec_tests {
    use super::{quality_tag, resolve_video_format_spec};

    #[test]
    fn resolves_high_fps_composite_and_opus() {
        assert_eq!(resolve_video_format_spec("2160p60"), "2160p60");
        assert_eq!(resolve_video_format_spec("1440P"), "1440p");
        assert_eq!(resolve_video_format_spec("itag-313"), "itag-313");
        assert_eq!(resolve_video_format_spec("itag-140-9"), "itag-140-9");
        assert_eq!(
            resolve_video_format_spec("itag-313|2160p:webm"),
            "itag-313|2160p:webm"
        );
        assert_eq!(
            resolve_video_format_spec("itag-299|1080p60:mp4"),
            "itag-299|1080p60:mp4"
        );
        assert_eq!(resolve_video_format_spec("itag-1|999p:avi"), "best");
        assert_eq!(resolve_video_format_spec("../evil"), "best");
        assert_eq!(quality_tag("OPUS", "original"), "Opus");
    }
}

#[cfg(test)]
mod hybrid_tests {
    use super::*;

    #[test]
    fn test_cookie_forwarding_https_only_and_direct_stream_allowlist() {
        let mut msg = IncomingMessage::default();
        msg.url = "https://cdn.example.com/video.mp4".to_string();
        msg.cookie = "sid=abc123; theme=dark".to_string();
        let (https_headers, _) = build_forward_headers(&msg, false);
        assert!(
            https_headers
                .iter()
                .any(|(k, v)| k == "Cookie" && v == "sid=abc123; theme=dark")
        );

        msg.url = "http://cdn.example.com/video.mp4".to_string();
        let (http_headers, _) = build_forward_headers(&msg, false);
        assert!(!http_headers.iter().any(|(k, _)| k == "Cookie"));

        assert!(is_allowed_direct_stream_url(
            "https://rr1---sn-test.googlevideo.com/videoplayback?itag=140",
            false
        ));
        assert!(!is_allowed_direct_stream_url(
            "https://evil.example.com/videoplayback?itag=140",
            false
        ));
        assert!(!is_allowed_direct_stream_url(
            "http://127.0.0.1:8080/audio.m4a",
            false
        ));
        assert!(is_allowed_direct_stream_url(
            "http://127.0.0.1:8080/audio.m4a",
            true
        ));
    }
}
