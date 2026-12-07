use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::domain::media_manifest::redact_urls_in_text;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageEvent {
    pub stage: String,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent_hint: Option<u8>,
}

pub type StageCallback = Arc<dyn Fn(StageEvent) + Send + Sync>;

#[derive(Clone)]
pub struct StageObserver(pub StageCallback);

impl std::fmt::Debug for StageObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StageObserver(..)")
    }
}

impl StageEvent {
    pub fn new(
        stage: impl Into<String>,
        detail: impl AsRef<str>,
        percent_hint: Option<u8>,
    ) -> Self {
        Self {
            stage: stage.into(),
            detail: redact_stage_detail(detail.as_ref()),
            percent_hint,
        }
    }
}

/// Redacts all URLs and bare/URL-encoded `key=value` / `key%3Dvalue` secret parameters
/// (`sig`, `lsig`, `signature`, `token`, `key`, `auth`, `secret`, `cookie`, `expire`,
/// `expires`, `ip`, `sid`, `s`, `sp`, `bui`, `spc`, `ei`, etc.) from diagnostic strings.
pub fn redact_stage_detail(raw: &str) -> String {
    redact_bare_query_secrets(&redact_urls_in_text(raw))
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn decode_hex_pair(hi: u8, lo: u8) -> Option<u8> {
    let h = char::from(hi).to_digit(16)? as u8;
    let l = char::from(lo).to_digit(16)? as u8;
    Some((h << 4) | l)
}

fn is_bare_key_boundary(bytes: &[u8], pos: usize) -> bool {
    if pos == 0 {
        return true;
    }
    if !is_ident_byte(bytes[pos - 1]) {
        return true;
    }
    if pos >= 3
        && let Some(decoded) = decode_hex_pair(bytes[pos - 2], bytes[pos - 1])
        && decoded.is_ascii()
        && !is_ident_byte(decoded)
    {
        let mut pct_idx = pos - 2;
        while pct_idx >= 2 && &bytes[pct_idx - 2..pct_idx] == b"25" {
            pct_idx -= 2;
        }
        if pct_idx >= 1 && bytes[pct_idx - 1] == b'%' {
            return true;
        }
    }
    false
}

fn is_encoded_delimiter_at(bytes: &[u8], idx: usize) -> bool {
    if idx + 2 >= bytes.len() || bytes[idx] != b'%' {
        return false;
    }
    let mut hex_idx = idx + 1;
    while hex_idx + 4 <= bytes.len() && &bytes[hex_idx..hex_idx + 2] == b"25" {
        hex_idx += 2;
    }
    if hex_idx + 1 >= bytes.len() {
        return false;
    }
    let Some(decoded) = decode_hex_pair(bytes[hex_idx], bytes[hex_idx + 1]) else {
        return false;
    };
    matches!(
        decoded,
        b'&' | b'#'
            | b';'
            | b' '
            | b'\t'
            | b'\r'
            | b'\n'
            | b'"'
            | b'\''
            | b','
            | b'<'
            | b'>'
            | b')'
            | b']'
    )
}

fn find_secret_value_end(out: &str, val_start: usize) -> usize {
    let rest = &out[val_start..];
    let bytes = rest.as_bytes();
    for (idx, ch) in rest.char_indices() {
        if ch.is_whitespace()
            || matches!(
                ch,
                '&' | '#' | '"' | '\'' | '<' | '>' | ')' | ']' | ',' | ';'
            )
            || is_encoded_delimiter_at(bytes, idx)
        {
            return val_start + idx;
        }
    }
    out.len()
}

pub(crate) fn redact_bare_query_secrets(text: &str) -> String {
    const SECRET_KEY_NAMES: &[&str] = &[
        "x-amz-security-token",
        "x-amz-signature",
        "x-amz-credential",
        "refresh_token",
        "access_token",
        "csrf_token",
        "auth_token",
        "id_token",
        "api_key",
        "signature",
        "credential",
        "expires",
        "session",
        "cookie",
        "expire",
        "secret",
        "bearer",
        "policy",
        "token",
        "hdnea",
        "lsig",
        "auth",
        "pass",
        "sig",
        "key",
        "pwd",
        "jwt",
        "sid",
        "bui",
        "spc",
        "ip",
        "sp",
        "ei",
        "s",
    ];

    let mut out = text.to_string();
    let has_pct = out.as_bytes().contains(&b'%');
    let has_double_pct = has_pct && out.contains("%25");
    let seps: &[&str] = if has_double_pct {
        &["=", "%3d", "%253d", "%25253d", "%2525253d"]
    } else if has_pct {
        &["=", "%3d"]
    } else {
        &["="]
    };

    for key_name in SECRET_KEY_NAMES {
        for sep in seps {
            let pattern = format!("{key_name}{sep}");
            let mut cursor = 0usize;
            while cursor < out.len() {
                let lower_tail = out[cursor..].to_ascii_lowercase();
                let Some(rel_pos) = lower_tail.find(&pattern) else {
                    break;
                };
                let pos = cursor + rel_pos;
                let val_start = pos + pattern.len();
                if !is_bare_key_boundary(out.as_bytes(), pos) {
                    cursor = val_start;
                    continue;
                }
                let val_end = find_secret_value_end(&out, val_start);
                if out[val_start..].starts_with("REDACTED")
                    && val_end == val_start + "REDACTED".len()
                {
                    cursor = val_end;
                    continue;
                }
                out.replace_range(val_start..val_end, "REDACTED");
                cursor = val_start + "REDACTED".len();
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stage_event_redacts_googlevideo_secrets_and_ip_expire() {
        let raw = "HTTP 403 for https://rr5---sn-u0g3uxax3-5q5z.googlevideo.com/videoplayback?itag=140&c=ANDROID&expire=1764140000&ip=203.0.113.42&sig=SECRET_SIG&lsig=SECRET_LSIG&ei=EI123&s=S999&sp=sig";
        let ev = StageEvent::new("http_status", raw, None);
        assert!(ev.detail.contains("itag=140"));
        assert!(ev.detail.contains("c=ANDROID"));
        assert!(!ev.detail.contains("1764140000"));
        assert!(!ev.detail.contains("203.0.113.42"));
        assert!(!ev.detail.contains("SECRET_SIG"));
        assert!(!ev.detail.contains("SECRET_LSIG"));
        assert!(!ev.detail.contains("EI123"));
        assert!(!ev.detail.contains("S999"));
        assert!(ev.detail.contains("expire=REDACTED"));
        assert!(ev.detail.contains("ip=REDACTED"));
        assert!(ev.detail.contains("sig=REDACTED"));
        assert!(ev.detail.contains("lsig=REDACTED"));
    }

    #[test]
    fn test_redact_stage_detail_advances_past_already_redacted_values() {
        let raw = "sig=REDACTED&token=abc123&cookie=sess=xyz&ip=1.2.3.4&status=200";
        let redacted = redact_stage_detail(raw);
        assert!(redacted.contains("sig=REDACTED"));
        assert!(redacted.contains("token=REDACTED"));
        assert!(redacted.contains("cookie=REDACTED"));
        assert!(redacted.contains("ip=REDACTED"));
        assert!(redacted.contains("status=200"));
        assert!(!redacted.contains("abc123"));
        assert!(!redacted.contains("sess=xyz"));
        assert!(!redacted.contains("1.2.3.4"));
    }

    #[test]
    fn test_redact_stage_detail_scrubs_url_encoded_nested_params_and_fragments() {
        let nested_url = "HTTP 403 for https://proxy.example.com/fetch?url=https%3A%2F%2Fcdn.example.com%2Fmedia%3Fsig%3DENCODED_SIG%26token%3DENCODED_TOK&itag=140";
        let redacted_nested = redact_stage_detail(nested_url);
        assert!(
            !redacted_nested.contains("ENCODED_SIG"),
            "{redacted_nested}"
        );
        assert!(
            !redacted_nested.contains("ENCODED_TOK"),
            "{redacted_nested}"
        );
        assert!(redacted_nested.contains("itag=140"), "{redacted_nested}");

        let bare_encoded = "proxy params: prefix%26Sig%3DENCODED_SIG%26token%3DENCODED_TOK%23sig%3DFRAG_SIG&itag%3D140&status=200";
        let redacted_bare = redact_stage_detail(bare_encoded);
        assert!(!redacted_bare.contains("ENCODED_SIG"), "{redacted_bare}");
        assert!(!redacted_bare.contains("ENCODED_TOK"), "{redacted_bare}");
        assert!(!redacted_bare.contains("FRAG_SIG"), "{redacted_bare}");
        assert!(redacted_bare.contains("itag%3D140"), "{redacted_bare}");
        assert!(redacted_bare.contains("status=200"), "{redacted_bare}");

        let frag = "Error on https://www.youtube.com/watch?v=abc123#sig=FRAG_SIG&token=FRAG_TOK";
        let redacted_frag = redact_stage_detail(frag);
        assert!(!redacted_frag.contains("FRAG_SIG"), "{redacted_frag}");
        assert!(!redacted_frag.contains("FRAG_TOK"), "{redacted_frag}");
        assert!(redacted_frag.contains("v=abc123"), "{redacted_frag}");
    }

    #[test]
    fn test_redact_stage_detail_scrubs_outer_key_and_multi_encoded_bare_fragment_and_nested_urls() {
        // Challenger 2 Probe 1: outer %3D query key
        let outer_key =
            "https://proxy.example.com/fetch?sig%3DKEY_LEAK_SIG%26token%3DKEY_LEAK_TOK&itag=140";
        let outer_redacted = redact_stage_detail(outer_key);
        assert!(!outer_redacted.contains("KEY_LEAK_SIG"), "{outer_redacted}");
        assert!(!outer_redacted.contains("KEY_LEAK_TOK"), "{outer_redacted}");
        assert!(outer_redacted.contains("itag=140"), "{outer_redacted}");

        // Challenger 2 Probe 2: double-encoded bare diagnostic text
        let double_bare = "HTTP 403 proxy payload: next=https%253A%252F%252Fcdn.example.com%252F%253Fsig%253DDOUBLE_BARE_SIG%2526token%253DDOUBLE_BARE_TOK&itag%253D140";
        let double_bare_redacted = redact_stage_detail(double_bare);
        assert!(
            !double_bare_redacted.contains("DOUBLE_BARE_SIG"),
            "{double_bare_redacted}"
        );
        assert!(
            !double_bare_redacted.contains("DOUBLE_BARE_TOK"),
            "{double_bare_redacted}"
        );
        assert!(
            double_bare_redacted.contains("itag%253D140"),
            "{double_bare_redacted}"
        );

        // Challenger 2 Probe 3: double-encoded #fragment
        let double_frag = "https://proxy.example.com/watch?v=abc123&itag=140#url=https%253A%252F%252Fcdn.example.com%252F%253Fsig%253DDOUBLE_FRAG_SIG%2526token%253DDOUBLE_FRAG_TOK";
        let double_frag_redacted = redact_stage_detail(double_frag);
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
        let triple_redacted = redact_stage_detail(triple_url);
        assert!(!triple_redacted.contains("TRIPLE_SIG"), "{triple_redacted}");
        assert!(!triple_redacted.contains("TRIPLE_TOK"), "{triple_redacted}");
        assert!(triple_redacted.contains("itag=140"), "{triple_redacted}");

        // Triple-encoded bare diagnostic text preserving safe itag%25253D140
        let triple_bare = "payload: next=https%25253A%25252F%25252Fcdn.example.com%25252F%25253Fsig%25253DTRIPLE_BARE_SIG%252526token%25253DTRIPLE_BARE_TOK%252526itag%25253D140";
        let triple_bare_redacted = redact_stage_detail(triple_bare);
        assert!(
            !triple_bare_redacted.contains("TRIPLE_BARE_SIG"),
            "{triple_bare_redacted}"
        );
        assert!(
            !triple_bare_redacted.contains("TRIPLE_BARE_TOK"),
            "{triple_bare_redacted}"
        );
        assert!(
            triple_bare_redacted.contains("itag%25253D140"),
            "{triple_bare_redacted}"
        );
    }
}
