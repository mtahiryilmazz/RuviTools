use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

pub const MANIFEST_SCHEMA_VERSION: &str = "1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuviManifest {
    pub schema_version: String,
    pub producer: ManifestProducer,
    pub source: ManifestSource,
    pub output: ManifestOutput,
    pub streams: Vec<ManifestStream>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subtitles: Vec<ManifestSubtitle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dual_stream: Option<DualStreamHandoff>,
    pub created_at: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DualStreamHandoff {
    pub video_path: String,
    pub audio_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestProducer {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestSource {
    pub url: String,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestOutput {
    pub path: String,
    pub container: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestStream {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestSubtitle {
    pub language: String,
    pub path: String,
    pub format: String,
}

use crate::domain::media_source::MediaSource;
use crate::domain::stream::StreamPayload;

fn is_sensitive_param_key(k: &str) -> bool {
    let lk = k.to_ascii_lowercase();
    [
        "token",
        "sig",
        "signature",
        "key",
        "auth",
        "secret",
        "pass",
        "pwd",
        "hdnea",
        "policy",
        "credential",
        "cookie",
        "expires",
        "session",
        "jwt",
        "bearer",
        "x-amz-",
    ]
    .iter()
    .any(|marker| lk.contains(marker))
        || matches!(
            lk.as_str(),
            "expire" | "sid" | "ip" | "s" | "sp" | "bui" | "spc" | "ei"
        )
}

fn redact_query_value(val: &str, depth: usize) -> String {
    let with_urls = if depth < 4 {
        redact_urls_in_text_with_depth(val, depth + 1)
    } else {
        val.to_string()
    };
    crate::telemetry::stage::redact_bare_query_secrets(&with_urls)
}

fn redact_fragment(frag: &str, depth: usize) -> String {
    let with_urls = if depth < 4 {
        redact_urls_in_text_with_depth(frag, depth + 1)
    } else {
        frag.to_string()
    };
    let scrubbed_pairs = if with_urls.contains('=') {
        with_urls
            .split('&')
            .map(|part| {
                if let Some((k, v)) = part.split_once('=') {
                    let scrubbed_k = if k.contains('=')
                        || k.contains('&')
                        || k.contains('?')
                        || k.contains('#')
                        || k.contains('%')
                        || k.contains("://")
                    {
                        redact_query_value(k, depth + 1)
                    } else {
                        k.to_string()
                    };
                    if is_sensitive_param_key(k) || is_sensitive_param_key(&scrubbed_k) {
                        format!("{scrubbed_k}=REDACTED")
                    } else {
                        format!("{scrubbed_k}={}", redact_query_value(v, depth + 1))
                    }
                } else {
                    part.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("&")
    } else {
        with_urls
    };
    crate::telemetry::stage::redact_bare_query_secrets(&scrubbed_pairs)
}

/// Redacts credentials and sensitive query/fragment parameters (`token`, `sig`, `key`, `auth`,
/// `secret`, `hdnea`, `policy`, etc., including `#fragment` and URL-encoded nested params)
/// before writing URLs to manifests, JSON output, or logs.
pub fn redact_sensitive_url(raw: &str) -> String {
    redact_sensitive_url_with_depth(raw, 0)
}

fn redact_sensitive_url_with_depth(raw: &str, depth: usize) -> String {
    let Ok(mut parsed) = Url::parse(raw) else {
        return raw.to_string();
    };
    if !parsed.username().is_empty() {
        let _ = parsed.set_username("REDACTED");
    }
    if parsed.password().is_some() {
        let _ = parsed.set_password(Some("REDACTED"));
    }

    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| {
            let k_owned = k.into_owned();
            let k_needs_scrub = k_owned.contains('=')
                || k_owned.contains('&')
                || k_owned.contains('?')
                || k_owned.contains('#')
                || k_owned.contains('%')
                || k_owned.contains("://");
            let scrubbed_k = if k_needs_scrub {
                redact_query_value(&k_owned, depth)
            } else {
                k_owned.clone()
            };
            if is_sensitive_param_key(&k_owned) || is_sensitive_param_key(&scrubbed_k) {
                let scrubbed_v = if v.is_empty() && (k_owned.contains('=') || scrubbed_k != k_owned)
                {
                    String::new()
                } else {
                    "REDACTED".to_string()
                };
                (scrubbed_k, scrubbed_v)
            } else {
                (scrubbed_k, redact_query_value(&v, depth))
            }
        })
        .collect();

    if !pairs.is_empty() {
        parsed.query_pairs_mut().clear().extend_pairs(pairs);
    }

    if let Some(frag) = parsed.fragment().map(ToString::to_string) {
        let scrubbed_frag = redact_fragment(&frag, depth);
        parsed.set_fragment(Some(&scrubbed_frag));
    }

    parsed.to_string()
}

/// Redacts all URL credentials and sensitive query tokens inside an arbitrary text message (e.g. errors/logs).
pub fn redact_urls_in_text(text: &str) -> String {
    redact_urls_in_text_with_depth(text, 0)
}

fn redact_urls_in_text_with_depth(text: &str, depth: usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(pos) = find_next_url_start(rest) {
        out.push_str(&rest[..pos]);
        let candidate_slice = &rest[pos..];
        let end = candidate_slice
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']'))
            .unwrap_or(candidate_slice.len());
        let raw_token = &candidate_slice[..end];
        let trimmed = raw_token.trim_end_matches(['.', ',', ';', ':']);
        let trailing = &raw_token[trimmed.len()..];
        out.push_str(&redact_sensitive_url_with_depth(trimmed, depth));
        out.push_str(trailing);
        rest = &candidate_slice[end..];
    }
    out.push_str(rest);
    out
}

fn find_next_url_start(haystack: &str) -> Option<usize> {
    let lower = haystack.to_ascii_lowercase();
    ["https://", "http://", "ftp://", "socks5://", "socks5h://"]
        .iter()
        .filter_map(|scheme| lower.find(scheme))
        .min()
}

/// Redacts all URLs inside a [`MediaSource`] before emitting it in `info` output or logs.
pub fn redact_media_source(source: &mut MediaSource) {
    source.url = redact_sensitive_url(&source.url);
    source.resolved_url = redact_sensitive_url(&source.resolved_url);
    for stream in &mut source.streams {
        match &mut stream.payload {
            StreamPayload::DirectHttp { url, .. } => {
                *url = redact_sensitive_url(url);
            }
            StreamPayload::Hls {
                playlist_url,
                init_segment_url,
                segments,
                ..
            } => {
                *playlist_url = redact_sensitive_url(playlist_url);
                if let Some(init) = init_segment_url.as_mut() {
                    *init = redact_sensitive_url(init);
                }
                for seg in segments {
                    seg.url = redact_sensitive_url(&seg.url);
                }
            }
            StreamPayload::Dash {
                mpd_url,
                init_segment_url,
                segments,
            } => {
                *mpd_url = redact_sensitive_url(mpd_url);
                if let Some(init) = init_segment_url.as_mut() {
                    *init = redact_sensitive_url(init);
                }
                for seg in segments {
                    seg.url = redact_sensitive_url(&seg.url);
                }
            }
        }
    }
    for sub in &mut source.subtitles {
        sub.url = redact_sensitive_url(&sub.url);
    }
}

pub fn utc_now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}

// Howard Hinnant civil-from-days algorithm (UTC epoch 1970-01-01)
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_redact_sensitive_url_scrubs_fragment_and_nested_encoded_params() {
        let frag_url = "https://www.youtube.com/watch?v=abc123#sig=FRAG_SIG&token=FRAG_TOK&t=12s";
        let frag_redacted = redact_sensitive_url(frag_url);
        assert!(!frag_redacted.contains("FRAG_SIG"), "{frag_redacted}");
        assert!(!frag_redacted.contains("FRAG_TOK"), "{frag_redacted}");
        assert!(frag_redacted.contains("sig=REDACTED"), "{frag_redacted}");
        assert!(frag_redacted.contains("token=REDACTED"), "{frag_redacted}");
        assert!(frag_redacted.contains("v=abc123"), "{frag_redacted}");
        assert!(frag_redacted.contains("t=12s"), "{frag_redacted}");

        let oauth_frag =
            "https://www.youtube.com/watch?v=abc123#access_token=ACC_TOK&sig%3DENC_FRAG_SIG";
        let oauth_redacted = redact_sensitive_url(oauth_frag);
        assert!(!oauth_redacted.contains("ACC_TOK"), "{oauth_redacted}");
        assert!(!oauth_redacted.contains("ENC_FRAG_SIG"), "{oauth_redacted}");
        assert!(
            oauth_redacted.contains("access_token=REDACTED"),
            "{oauth_redacted}"
        );

        let nested = "https://proxy.example.com/fetch?url=https%3A%2F%2Fcdn.example.com%2Fmedia%3Fsig%3DENCODED_SIG%26token%3DENCODED_TOK&itag=140";
        let nested_redacted = redact_sensitive_url(nested);
        assert!(
            !nested_redacted.contains("ENCODED_SIG"),
            "{nested_redacted}"
        );
        assert!(
            !nested_redacted.contains("ENCODED_TOK"),
            "{nested_redacted}"
        );
        assert!(nested_redacted.contains("itag=140"), "{nested_redacted}");
        assert!(nested_redacted.contains("REDACTED"), "{nested_redacted}");
    }

    #[test]
    fn test_redact_sensitive_url_scrubs_encoded_outer_keys_and_multi_encoded_fragments_and_urls() {
        // Challenger 2 Probe 1: outer %3D query key leak
        let outer_key =
            "https://proxy.example.com/fetch?sig%3DKEY_LEAK_SIG%26token%3DKEY_LEAK_TOK&itag=140";
        let outer_redacted = redact_sensitive_url(outer_key);
        assert!(!outer_redacted.contains("KEY_LEAK_SIG"), "{outer_redacted}");
        assert!(!outer_redacted.contains("KEY_LEAK_TOK"), "{outer_redacted}");
        assert!(outer_redacted.contains("itag=140"), "{outer_redacted}");
        assert_eq!(redact_sensitive_url(&outer_redacted), outer_redacted);

        // Double-encoded outer query key (%253D / %2526)
        let outer_double = "https://proxy.example.com/fetch?sig%253DDOUBLE_KEY_SIG%2526token%253DDOUBLE_KEY_TOK&itag%3D140";
        let outer_double_redacted = redact_sensitive_url(outer_double);
        assert!(
            !outer_double_redacted.contains("DOUBLE_KEY_SIG"),
            "{outer_double_redacted}"
        );
        assert!(
            !outer_double_redacted.contains("DOUBLE_KEY_TOK"),
            "{outer_double_redacted}"
        );
        assert!(
            outer_double_redacted.contains("itag%3D140"),
            "{outer_double_redacted}"
        );

        // Challenger 2 Probe 3: double-encoded #fragment
        let double_frag = "https://proxy.example.com/watch?v=abc123&itag=140#url=https%253A%252F%252Fcdn.example.com%252F%253Fsig%253DDOUBLE_FRAG_SIG%2526token%253DDOUBLE_FRAG_TOK";
        let double_frag_redacted = redact_sensitive_url(double_frag);
        assert!(
            !double_frag_redacted.contains("DOUBLE_FRAG_SIG"),
            "{double_frag_redacted}"
        );
        assert!(
            !double_frag_redacted.contains("DOUBLE_FRAG_TOK"),
            "{double_frag_redacted}"
        );
        assert!(
            double_frag_redacted.contains("v=abc123"),
            "{double_frag_redacted}"
        );
        assert!(
            double_frag_redacted.contains("itag=140"),
            "{double_frag_redacted}"
        );

        // Challenger 2 Probe 4: triple-encoded nested url param
        let triple_url = "https://proxy.example.com/fetch?url=https%25253A%25252F%25252Fcdn.example.com%25252F%25253Fsig%25253DTRIPLE_SIG%252526token%25253DTRIPLE_TOK&itag=140";
        let triple_redacted = redact_sensitive_url(triple_url);
        assert!(!triple_redacted.contains("TRIPLE_SIG"), "{triple_redacted}");
        assert!(!triple_redacted.contains("TRIPLE_TOK"), "{triple_redacted}");
        assert!(triple_redacted.contains("itag=140"), "{triple_redacted}");
    }
}
