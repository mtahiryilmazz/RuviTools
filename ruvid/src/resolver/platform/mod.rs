pub mod youtube;

use async_trait::async_trait;
use url::Url;

use crate::domain::media_source::MediaSource;
use crate::error::RuviResult;
use crate::resolver::ResolveContext;

#[async_trait]
pub trait PlatformResolver: Send + Sync {
    fn name(&self) -> &'static str;
    fn can_handle(&self, url: &Url, content_type: &str) -> bool;
    async fn resolve(
        &self,
        ctx: &ResolveContext,
        original_url: &str,
        final_url: &Url,
        html_body: &str,
    ) -> RuviResult<Option<String>>;
}

pub struct HtmlMetadataPlatformResolver;

#[async_trait]
impl PlatformResolver for HtmlMetadataPlatformResolver {
    fn name(&self) -> &'static str {
        "html_metadata"
    }

    fn can_handle(&self, _url: &Url, content_type: &str) -> bool {
        content_type.contains("text/html") || content_type.contains("application/xhtml+xml")
    }

    async fn resolve(
        &self,
        _ctx: &ResolveContext,
        _original_url: &str,
        final_url: &Url,
        html_body: &str,
    ) -> RuviResult<Option<String>> {
        if let Some(found) = extract_media_url_from_html(html_body)
            && let Ok(joined) = final_url.join(&found)
        {
            return Ok(Some(joined.to_string()));
        }
        Ok(None)
    }
}

pub fn extract_title_from_html(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title>")?;
    let after = &html[start + 7..];
    let end = after.to_ascii_lowercase().find("</title>")?;
    let title = after[..end].trim();
    if title.is_empty() {
        None
    } else {
        Some(title.to_string())
    }
}

fn is_usable_media_url(val: &str) -> bool {
    let lower = val.trim().to_ascii_lowercase();
    !lower.is_empty()
        && !lower.starts_with("blob:")
        && !lower.starts_with("data:")
        && !lower.starts_with("javascript:")
        && !lower.starts_with('#')
}

fn is_http_url(val: &str) -> bool {
    let lower = val.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

pub fn extract_media_url_from_html(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();

    // 1. OpenGraph og:video* and Twitter twitter:player:stream meta tags
    for marker in [
        "property=\"og:video:secure_url\"",
        "property='og:video:secure_url'",
        "property=\"og:video:url\"",
        "property='og:video:url'",
        "property=\"og:video\"",
        "property='og:video'",
        "name=\"twitter:player:stream\"",
        "name='twitter:player:stream'",
    ] {
        if let Some(pos) = lower.find(marker) {
            let tag_start = html[..pos].rfind('<').unwrap_or(pos);
            if let Some(tag_end) = html[pos..].find('>') {
                let tag = &html[tag_start..pos + tag_end];
                if let Some(content) = extract_attr(tag, "content")
                    && is_usable_media_url(&content)
                {
                    return Some(content);
                }
            }
        }
    }

    // 2. HTML5 <video src="...">, <audio src="...">, and <source src="...">
    // Prefer non-blob http(s) URLs first, then non-blob relative URLs.
    let mut relative_fallback: Option<String> = None;
    for tag_name in ["<video", "<audio", "<source"] {
        let mut search_from = 0usize;
        while let Some(rel_pos) = lower[search_from..].find(tag_name) {
            let pos = search_from + rel_pos;
            let after_name = pos + tag_name.len();
            search_from = after_name;
            let boundary_ok = html[after_name..]
                .chars()
                .next()
                .is_some_and(|c| c.is_whitespace() || c == '>' || c == '/');
            if !boundary_ok {
                continue;
            }
            if let Some(end) = html[pos..].find('>') {
                let tag = &html[pos..pos + end];
                if let Some(src) = extract_attr(tag, "src")
                    && is_usable_media_url(&src)
                {
                    if is_http_url(&src) {
                        return Some(src);
                    }
                    if relative_fallback.is_none() {
                        relative_fallback = Some(src);
                    }
                }
            }
        }
    }
    if let Some(rel) = relative_fallback {
        return Some(rel);
    }

    // 3. JSON-LD "contentUrl": "..."
    if let Some(pos) = html.find("\"contentUrl\"") {
        let after = &html[pos + "\"contentUrl\"".len()..];
        if let Some(colon) = after.find(':') {
            let after_colon = after[colon + 1..].trim_start();
            if let Some(quoted) = after_colon.strip_prefix('"')
                && let Some(end) = quoted.find('"')
            {
                let candidate = quoted[..end].trim();
                if is_usable_media_url(candidate) {
                    return Some(candidate.to_string());
                }
            }
        }
    }

    None
}

fn extract_attr(tag: &str, attr_name: &str) -> Option<String> {
    let lower_tag = tag.to_ascii_lowercase();
    let lower_attr = attr_name.to_ascii_lowercase();
    for quote in ['"', '\''] {
        let needle = format!("{lower_attr}={quote}");
        if let Some(pos) = lower_tag.find(&needle) {
            let val_start = pos + needle.len();
            let after = &tag[val_start..];
            if let Some(end) = after.find(quote) {
                let val = after[..end].trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

pub fn with_html_title(mut source: MediaSource, title: Option<String>) -> MediaSource {
    if let Some(t) = title {
        source.title = t;
    }
    source
}
