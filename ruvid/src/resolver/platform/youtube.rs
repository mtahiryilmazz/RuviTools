use serde_json::{Value, json};
use url::Url;

use crate::domain::media_source::{Chapter, MediaSource, SourceKind, SubtitleTrack};
use crate::domain::stream::{MediaStream, StreamKind, StreamPayload};
use crate::error::{RuviError, RuviResult};
use crate::resolver::ResolveContext;

const ANDROID_USER_AGENT: &str = "com.google.android.youtube/20.10.38 (Linux; U; Android 14) gzip";
const ANDROID_VR_USER_AGENT: &str = "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip";
const IOS_USER_AGENT: &str =
    "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)";
const TV_EMBED_USER_AGENT: &str = "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version";
const WATCH_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub const INNERTUBE_PROFILE_COUNT: usize = 5;

pub fn is_youtube_url(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    lower == "youtu.be"
        || lower == "youtube.com"
        || lower.ends_with(".youtube.com")
        || lower == "youtube-nocookie.com"
        || lower.ends_with(".youtube-nocookie.com")
}

pub fn extract_video_id(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    if host == "youtu.be" {
        return url
            .path_segments()
            .and_then(|mut s| s.next())
            .filter(|id| !id.is_empty())
            .map(ToString::to_string);
    }
    for (k, v) in url.query_pairs() {
        if k == "v" && !v.is_empty() {
            return Some(v.into_owned());
        }
    }
    let segs: Vec<&str> = url
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    if segs.len() >= 2 && matches!(segs[0], "shorts" | "embed" | "live" | "v") {
        return Some(segs[1].to_string());
    }
    None
}

/// Resolves YouTube media from already-fetched HTML page.
/// 1. Queries YouTube's Innertube `/youtubei/v1/player` JSON API across resilient mobile/VR/TV profiles.
/// 2. Verifies non-loopback `googlevideo.com` URLs do not immediately return HTTP 403 before accepting a profile.
/// 3. Falls back to HTML-embedded `ytInitialPlayerResponse`.
pub async fn resolve_youtube_from_html(
    ctx: &ResolveContext,
    raw_url: &str,
    final_url: &Url,
    html: &str,
) -> RuviResult<Option<MediaSource>> {
    resolve_youtube_from_html_skipping(ctx, raw_url, final_url, html, 0).await
}

pub async fn resolve_youtube_from_html_skipping(
    ctx: &ResolveContext,
    raw_url: &str,
    final_url: &Url,
    html: &str,
    skip_profiles: usize,
) -> RuviResult<Option<MediaSource>> {
    resolve_youtube_from_html_for_spec(ctx, raw_url, final_url, html, "best", None, skip_profiles)
        .await
}

pub async fn resolve_youtube_from_html_for_spec(
    ctx: &ResolveContext,
    raw_url: &str,
    final_url: &Url,
    html: &str,
    format_spec: &str,
    audio_lang: Option<&str>,
    skip_profiles: usize,
) -> RuviResult<Option<MediaSource>> {
    let parsed_raw = ctx.validate_url(raw_url).ok();
    let is_yt = is_youtube_url(final_url)
        || parsed_raw.as_ref().is_some_and(is_youtube_url)
        || html.contains("ytInitialPlayerResponse")
        || html.contains("youtube.com")
        || html.contains("youtu.be");

    if !is_yt {
        return Ok(None);
    }

    let video_id =
        extract_video_id(final_url).or_else(|| parsed_raw.as_ref().and_then(extract_video_id));

    if let Some(video_id) = video_id {
        let innertube_base = Url::parse(&format!(
            "{}://{}{}",
            final_url.scheme(),
            final_url.host_str().unwrap_or("www.youtube.com"),
            final_url
                .port()
                .map(|p| format!(":{p}"))
                .unwrap_or_default()
        ))
        .unwrap_or_else(|_| final_url.clone());

        if let Ok(api_url) = innertube_base.join("/youtubei/v1/player?prettyPrint=false") {
            let is_loopback = final_url.host_str().is_some_and(|h| {
                h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1"
            });
            let probe_loopback = std::env::var("RUVID_PROBE_LOOPBACK").as_deref() == Ok("1");
            static LAST_WORKING_CLIENT: std::sync::Mutex<Option<InnertubeClient>> =
                std::sync::Mutex::new(None);

            let base_order = [
                InnertubeClient::Ios,
                InnertubeClient::Android,
                InnertubeClient::AndroidVr,
                InnertubeClient::TvHtml5,
                InnertubeClient::WebEmbedded,
            ];
            let mut ordered_profiles: Vec<InnertubeClient> = Vec::with_capacity(base_order.len());
            if !is_loopback
                && let Some(rec) = crate::storage::route_cache::lookup_route(raw_url)
                && let Some(ref cname) = rec.innertube_client
                && let Some(cached) = InnertubeClient::from_name(cname)
            {
                ctx.emit_stage(
                    "route_cache",
                    format!(
                        "Veritabanından kayıtlı yöntem deneniyor: {}",
                        cached.client_name()
                    ),
                    None,
                );
                ordered_profiles.push(cached);
            }
            if !is_loopback
                && let Ok(guard) = LAST_WORKING_CLIENT.lock()
                && let Some(cached) = *guard
                && !ordered_profiles.contains(&cached)
            {
                ordered_profiles.push(cached);
            }
            for p in base_order {
                if !ordered_profiles.contains(&p) {
                    ordered_profiles.push(p);
                }
            }

            let mut playable_sources: Vec<(InnertubeClient, MediaSource)> = Vec::new();
            for profile in ordered_profiles {
                // Never send desktop web visitor_data to mobile/VR/TV Innertube clients,
                // as mismatched visitorData triggers Google HTTP 403 on googlevideo.com.
                match query_innertube_player(ctx, &api_url, &video_id, None, profile).await {
                    Ok(player_json) => {
                        match parse_player_response_json(
                            raw_url,
                            &innertube_base,
                            &player_json,
                            Some(profile.user_agent()),
                        ) {
                            Ok(Some(source)) => {
                                ctx.emit_stage(
                                    "innertube",
                                    format!(
                                        "{} ({}) -> OK ({} akış)",
                                        profile.client_name(),
                                        profile.client_version(),
                                        source.streams.len()
                                    ),
                                    None,
                                );
                                playable_sources.push((profile, source));
                                if playable_sources.len() > skip_profiles {
                                    let (_, ref src) = playable_sources[playable_sources.len() - 1];
                                    ctx.emit_stage(
                                        "client_select",
                                        format!(
                                            "Innertube client {} ({})",
                                            profile.client_name(),
                                            profile.client_version()
                                        ),
                                        None,
                                    );
                                    if probe_stream_not_forbidden_for_spec(
                                        ctx,
                                        src,
                                        profile.user_agent(),
                                        format_spec,
                                        audio_lang,
                                    )
                                    .await
                                    {
                                        if !is_loopback
                                            && let Ok(mut guard) = LAST_WORKING_CLIENT.lock()
                                        {
                                            *guard = Some(profile);
                                        }
                                        set_last_selected_innertube_client(Some(profile));
                                        return Ok(Some(src.clone()));
                                    }
                                    ctx.emit_stage(
                                        "http_status",
                                        format!(
                                            "Stream probe HTTP 403/401 for Innertube client {}",
                                            profile.client_name()
                                        ),
                                        None,
                                    );
                                }
                            }
                            Ok(None) => {
                                let pstat = player_json
                                    .pointer("/playabilityStatus/status")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("NO_STREAMS");
                                let reason = player_json
                                    .pointer("/playabilityStatus/reason")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                ctx.emit_stage(
                                    "innertube",
                                    if reason.is_empty() {
                                        format!("{} -> {pstat}", profile.client_name())
                                    } else {
                                        format!("{} -> {pstat}: {reason}", profile.client_name())
                                    },
                                    None,
                                );
                            }
                            Err(e) => {
                                ctx.emit_stage(
                                    "innertube",
                                    format!("{} -> parse err: {e}", profile.client_name()),
                                    None,
                                );
                            }
                        }
                    }
                    Err(e) => {
                        ctx.emit_stage(
                            "innertube",
                            format!("{} -> req err: {e}", profile.client_name()),
                            None,
                        );
                    }
                }
            }
            if !playable_sources.is_empty() {
                if skip_profiles >= playable_sources.len() {
                    return Err(RuviError::Network(
                        "HTTP 403: all Innertube client profiles exhausted".to_string(),
                    ));
                }
                if !is_loopback || probe_loopback {
                    return Err(RuviError::Network(
                        "HTTP 403: all Innertube stream probes forbidden on current network route"
                            .to_string(),
                    ));
                }
                return Ok(Some(playable_sources.swap_remove(skip_profiles).1));
            }
        }
    }

    // Fall back to HTML-embedded ytInitialPlayerResponse (e.g. offline test fixtures)
    if let Ok(Some(native_html_source)) = extract_youtube_player_response(raw_url, final_url, html)
    {
        return Ok(Some(native_html_source));
    }

    Ok(None)
}

/// Resolves a YouTube URL completely in pure Rust:
/// 1. Fetches watch HTML (supports offline/mock `ytInitialPlayerResponse` fixtures too).
/// 2. Invokes `resolve_youtube_from_html`.
pub async fn resolve_youtube_url(ctx: &ResolveContext, raw_url: &str) -> RuviResult<MediaSource> {
    resolve_youtube_url_skipping(ctx, raw_url, 0).await
}

pub async fn resolve_youtube_url_skipping(
    ctx: &ResolveContext,
    raw_url: &str,
    skip_profiles: usize,
) -> RuviResult<MediaSource> {
    resolve_youtube_url_for_spec(ctx, raw_url, "best", None, skip_profiles).await
}

pub async fn resolve_youtube_url_for_spec(
    ctx: &ResolveContext,
    raw_url: &str,
    format_spec: &str,
    audio_lang: Option<&str>,
    skip_profiles: usize,
) -> RuviResult<MediaSource> {
    let parsed = ctx.validate_url(raw_url)?;
    let is_loopback = parsed
        .host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1");

    // Fast path for real YouTube URLs: query Innertube `/youtubei/v1/player` directly by video_id
    // without downloading the ~850 KB desktop watch HTML page first (~1000ms saved).
    if !is_loopback && is_youtube_url(&parsed) && extract_video_id(&parsed).is_some() {
        match resolve_youtube_from_html_for_spec(
            ctx,
            raw_url,
            &parsed,
            "",
            format_spec,
            audio_lang,
            skip_profiles,
        )
        .await
        {
            Ok(Some(source)) => return Ok(source),
            Err(err) if skip_profiles > 0 => return Err(err),
            Ok(None) | Err(_) => {}
        }
    }

    let (html, final_url, _) = fetch_watch_html(ctx, parsed.as_str()).await?;

    if let Some(source) = resolve_youtube_from_html_for_spec(
        ctx,
        raw_url,
        &final_url,
        &html,
        format_spec,
        audio_lang,
        skip_profiles,
    )
    .await?
    {
        return Ok(source);
    }

    Err(RuviError::Unsupported(
        "YouTube Innertube returned no direct playable streams for this video".to_string(),
    ))
}

async fn probe_single_stream_url(
    ctx: &ResolveContext,
    stream: Option<&MediaStream>,
    user_agent: &str,
) -> bool {
    let Some(stream) = stream else {
        return true;
    };
    let StreamPayload::DirectHttp { ref url, .. } = stream.payload else {
        return true;
    };
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    let probe_loopback = std::env::var("RUVID_PROBE_LOOPBACK").as_deref() == Ok("1");
    if !probe_loopback && let Some(host) = parsed.host_str() {
        let lower = host.to_ascii_lowercase();
        if lower == "127.0.0.1" || lower == "localhost" || lower == "::1" {
            return true;
        }
    }
    match ctx
        .client
        .get(parsed)
        .header(reqwest::header::USER_AGENT, user_agent)
        .header(reqwest::header::ACCEPT, "*/*")
        .header(reqwest::header::RANGE, "bytes=0-0")
        .send()
        .await
    {
        Ok(resp) => {
            let code = resp.status().as_u16();
            code != 403 && code != 401
        }
        Err(_) => false,
    }
}

async fn probe_stream_not_forbidden_for_spec(
    ctx: &ResolveContext,
    source: &MediaSource,
    user_agent: &str,
    format_spec: &str,
    audio_lang: Option<&str>,
) -> bool {
    if let Some((video_candidate, audio_candidate)) =
        crate::domain::selection::select_stream_pair_with_lang(
            &source.streams,
            format_spec,
            audio_lang,
        )
    {
        return probe_single_stream_url(ctx, Some(video_candidate), user_agent).await
            && probe_single_stream_url(ctx, Some(audio_candidate), user_agent).await;
    }

    if let Ok(selected) =
        crate::domain::selection::select_stream_with_lang(&source.streams, format_spec, audio_lang)
    {
        return probe_single_stream_url(ctx, Some(selected), user_agent).await;
    }

    let audio_candidate = source
        .streams
        .iter()
        .find(|s| s.id == "itag-140" || s.kind == StreamKind::Audio);
    let video_candidate = source
        .streams
        .iter()
        .find(|s| matches!(s.kind, StreamKind::Video | StreamKind::VideoAudio));
    if audio_candidate.is_none() && video_candidate.is_none() {
        return false;
    }
    probe_single_stream_url(ctx, audio_candidate, user_agent).await
        && probe_single_stream_url(ctx, video_candidate, user_agent).await
}

static LAST_SELECTED_CLIENT: std::sync::Mutex<Option<InnertubeClient>> =
    std::sync::Mutex::new(None);

fn set_last_selected_innertube_client(client: Option<InnertubeClient>) {
    if let Ok(mut guard) = LAST_SELECTED_CLIENT.lock() {
        *guard = client;
    }
}

pub fn last_selected_innertube_client() -> Option<&'static str> {
    LAST_SELECTED_CLIENT
        .lock()
        .ok()
        .and_then(|g| g.map(|c| c.client_name()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InnertubeClient {
    AndroidVr,
    Ios,
    Android,
    WebEmbedded,
    TvHtml5,
}

impl InnertubeClient {
    fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_uppercase().as_str() {
            "ANDROID_VR" => Some(Self::AndroidVr),
            "IOS" => Some(Self::Ios),
            "ANDROID" => Some(Self::Android),
            "WEB_EMBEDDED_PLAYER" => Some(Self::WebEmbedded),
            "TVHTML5" => Some(Self::TvHtml5),
            _ => None,
        }
    }

    fn client_name(self) -> &'static str {
        match self {
            Self::AndroidVr => "ANDROID_VR",
            Self::Ios => "IOS",
            Self::Android => "ANDROID",
            Self::WebEmbedded => "WEB_EMBEDDED_PLAYER",
            Self::TvHtml5 => "TVHTML5",
        }
    }

    fn client_id(self) -> &'static str {
        match self {
            Self::AndroidVr => "28",
            Self::Ios => "5",
            Self::Android => "3",
            Self::WebEmbedded => "56",
            Self::TvHtml5 => "7",
        }
    }

    fn client_version(self) -> &'static str {
        match self {
            Self::AndroidVr => "1.65.10",
            Self::Ios => "20.10.4",
            Self::Android => "20.10.38",
            Self::WebEmbedded => "1.20250310.01.00",
            Self::TvHtml5 => "7.20250312.16.00",
        }
    }

    fn user_agent(self) -> &'static str {
        match self {
            Self::AndroidVr => ANDROID_VR_USER_AGENT,
            Self::Ios => IOS_USER_AGENT,
            Self::Android => ANDROID_USER_AGENT,
            Self::WebEmbedded => WATCH_USER_AGENT,
            Self::TvHtml5 => TV_EMBED_USER_AGENT,
        }
    }

    fn origin_referer(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::WebEmbedded | Self::TvHtml5 => {
                Some(("https://www.youtube.com", "https://www.youtube.com/"))
            }
            _ => None,
        }
    }

    fn client_context(self, visitor_data: Option<&str>) -> Value {
        let mut client = match self {
            Self::AndroidVr => json!({
                "clientName": "ANDROID_VR",
                "clientVersion": "1.65.10",
                "deviceMake": "Oculus",
                "deviceModel": "Quest 3",
                "osName": "Android",
                "osVersion": "12L",
                "androidSdkVersion": 32,
                "hl": "en",
                "gl": "US"
            }),
            Self::Android => json!({
                "clientName": "ANDROID",
                "clientVersion": "20.10.38",
                "deviceMake": "Google",
                "deviceModel": "Pixel 8",
                "osName": "Android",
                "osVersion": "14",
                "androidSdkVersion": 34,
                "hl": "en",
                "gl": "US"
            }),
            Self::Ios => json!({
                "clientName": "IOS",
                "clientVersion": "20.10.4",
                "deviceMake": "Apple",
                "deviceModel": "iPhone16,2",
                "osName": "iPhone",
                "osVersion": "18.3.2.22D82",
                "hl": "en",
                "gl": "US"
            }),
            Self::WebEmbedded => json!({
                "clientName": "WEB_EMBEDDED_PLAYER",
                "clientVersion": "1.20250310.01.00",
                "hl": "en",
                "gl": "US"
            }),
            Self::TvHtml5 => json!({
                "clientName": "TVHTML5",
                "clientVersion": "7.20250312.16.00",
                "hl": "en",
                "gl": "US"
            }),
        };
        if let Some(vd) = visitor_data
            && let Some(obj) = client.as_object_mut()
        {
            obj.insert("visitorData".to_string(), Value::String(vd.to_string()));
        }
        client
    }

    fn third_party(self) -> Option<Value> {
        match self {
            Self::WebEmbedded => Some(json!({ "embedUrl": "https://www.youtube.com/" })),
            _ => None,
        }
    }
}

async fn fetch_watch_html(ctx: &ResolveContext, url: &str) -> RuviResult<(String, Url, String)> {
    let parsed = ctx.validate_url(url)?;
    let mut req = ctx
        .client
        .get(parsed)
        .header(reqwest::header::USER_AGENT, WATCH_USER_AGENT)
        .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9");
    if !ctx.custom_headers.contains_key(reqwest::header::ACCEPT) {
        req = req.header(
            reqwest::header::ACCEPT,
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        );
    }
    if !ctx.custom_headers.contains_key("sec-fetch-mode") {
        req = req.header("sec-fetch-mode", "navigate");
    }
    let resp = req
        .send()
        .await
        .map_err(|err| RuviError::Network(format!("YouTube watch request failed: {err}")))?;
    let final_url = resp.url().clone();
    crate::resolver::validate_url_security(&final_url, ctx.allow_private_net)?;
    if !resp.status().is_success() {
        return Err(RuviError::Network(format!(
            "HTTP {} fetching YouTube watch page {}",
            resp.status().as_u16(),
            final_url
        )));
    }
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = resp
        .bytes()
        .await
        .map_err(|err| RuviError::Network(format!("failed reading YouTube HTML: {err}")))?;
    if bytes.len() > crate::resolver::MAX_MANIFEST_BYTES {
        return Err(RuviError::Unsupported(
            "YouTube watch page exceeded maximum allowed size".to_string(),
        ));
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), final_url, ct))
}

async fn query_innertube_player(
    ctx: &ResolveContext,
    api_url: &Url,
    video_id: &str,
    visitor_data: Option<&str>,
    profile: InnertubeClient,
) -> RuviResult<Value> {
    let mut context = json!({
        "client": profile.client_context(visitor_data)
    });
    if let Some(tp) = profile.third_party()
        && let Some(obj) = context.as_object_mut()
    {
        obj.insert("thirdParty".to_string(), tp);
    }
    let payload = json!({
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "context": context
    });

    let mut req = ctx
        .client
        .post(api_url.clone())
        .header(reqwest::header::USER_AGENT, profile.user_agent())
        .header(reqwest::header::ACCEPT, "*/*")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header("X-YouTube-Client-Name", profile.client_id())
        .header("X-YouTube-Client-Version", profile.client_version())
        .json(&payload);

    if let Some((origin, referer)) = profile.origin_referer() {
        req = req
            .header(reqwest::header::ORIGIN, origin)
            .header(reqwest::header::REFERER, referer);
    }

    if let Some(vd) = visitor_data {
        req = req.header("X-Goog-Visitor-Id", vd);
    }

    let resp = req
        .send()
        .await
        .map_err(|err| RuviError::Network(format!("YouTube Innertube request failed: {err}")))?;

    if !resp.status().is_success() {
        return Err(RuviError::Network(format!(
            "YouTube Innertube returned HTTP {}",
            resp.status().as_u16()
        )));
    }

    resp.json::<Value>().await.map_err(|err| {
        RuviError::Unsupported(format!("invalid JSON from YouTube Innertube: {err}"))
    })
}

pub fn extract_visitor_data(html: &str) -> Option<String> {
    let marker = "\"VISITOR_DATA\":\"";
    let start = html.find(marker)? + marker.len();
    let end = html[start..].find('"')?;
    let val = &html[start..start + end];
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

pub fn extract_youtube_player_response(
    original_url: &str,
    base_url: &Url,
    html: &str,
) -> RuviResult<Option<MediaSource>> {
    let Some(json_str) = extract_balanced_json_after(html, "ytInitialPlayerResponse") else {
        return Ok(None);
    };

    let root: Value = serde_json::from_str(&json_str).map_err(|err| {
        RuviError::Unsupported(format!("invalid ytInitialPlayerResponse JSON: {err}"))
    })?;

    parse_player_response_json(original_url, base_url, &root, None)
}

pub fn parse_player_response_json(
    original_url: &str,
    base_url: &Url,
    root: &Value,
    client_ua: Option<&str>,
) -> RuviResult<Option<MediaSource>> {
    if let Some(status) = root
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
        && !status.eq_ignore_ascii_case("OK")
    {
        let reason = root
            .pointer("/playabilityStatus/reason")
            .and_then(Value::as_str)
            .unwrap_or(status);
        return Err(RuviError::Unsupported(format!(
            "YouTube media not playable ({status}): {reason}"
        )));
    }

    let title = root
        .pointer("/videoDetails/title")
        .and_then(Value::as_str)
        .unwrap_or("youtube_video")
        .to_string();

    let mut streams = Vec::new();
    let mut saw_cipher_only = false;

    if let Some(formats) = root
        .pointer("/streamingData/formats")
        .and_then(Value::as_array)
    {
        for fmt in formats {
            if let Some(stream) = parse_player_format(fmt, base_url, true, streams.len()) {
                streams.push(stream);
            } else if fmt.get("signatureCipher").is_some() || fmt.get("cipher").is_some() {
                saw_cipher_only = true;
            }
        }
    }

    if let Some(adaptive) = root
        .pointer("/streamingData/adaptiveFormats")
        .and_then(Value::as_array)
    {
        for fmt in adaptive {
            if let Some(mut stream) = parse_player_format(fmt, base_url, false, streams.len()) {
                // Disambiguate if another stream already shares the same itag ID (e.g. multi-language audio dubs)
                if streams.iter().any(|s| s.id == stream.id) {
                    if let Some(ref lang) = stream.language {
                        stream.id = format!("{}-{lang}", stream.id);
                    } else {
                        stream.id = format!("{}-{}", stream.id, streams.len());
                    }
                }
                streams.push(stream);
            }
        }
    }

    if let Some(hls_url) = root
        .pointer("/streamingData/hlsManifestUrl")
        .and_then(Value::as_str)
    {
        let joined = base_url
            .join(hls_url)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| hls_url.to_string());
        streams.push(MediaStream {
            id: "yt-hls".to_string(),
            kind: StreamKind::VideoAudio,
            container: "ts".to_string(),
            width: None,
            height: None,
            bandwidth_bps: None,
            codecs: None,
            frame_rate: None,
            language: None,
            init_byte_range: None,
            payload: StreamPayload::Hls {
                playlist_url: joined,
                init_segment_url: None,
                segments: Vec::new(),
                is_vod: true,
            },
        });
    }

    if streams.is_empty() {
        if saw_cipher_only {
            return Err(RuviError::Unsupported(
                "YouTube format uses ciphered signature; try Innertube mobile client".to_string(),
            ));
        }
        return Ok(None);
    }

    let mut subtitles = Vec::new();
    if let Some(captions) = root
        .pointer("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .and_then(Value::as_array)
    {
        for cap in captions {
            if let Some(sub_url) = cap.get("baseUrl").and_then(Value::as_str) {
                let joined = base_url
                    .join(sub_url)
                    .map(|u| u.to_string())
                    .unwrap_or_else(|_| sub_url.to_string());
                let lang = cap
                    .get("languageCode")
                    .and_then(Value::as_str)
                    .unwrap_or("und")
                    .to_string();
                let name = cap
                    .pointer("/name/simpleText")
                    .or_else(|| cap.pointer("/name/runs/0/text"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let is_auto = cap
                    .get("kind")
                    .and_then(Value::as_str)
                    .is_some_and(|k| k.eq_ignore_ascii_case("asr"))
                    || cap
                        .get("vssId")
                        .and_then(Value::as_str)
                        .is_some_and(|v| v.starts_with("a."));
                subtitles.push(SubtitleTrack {
                    language: lang,
                    name,
                    url: joined,
                    format: "vtt".to_string(),
                    is_auto,
                });
            }
        }
    }

    let chapters = parse_youtube_chapters(root);

    let default_ext = streams
        .iter()
        .find(|s| s.kind == StreamKind::VideoAudio)
        .or_else(|| streams.first())
        .map(|s| s.container.clone())
        .unwrap_or_else(|| "mp4".to_string());

    Ok(Some(MediaSource {
        url: original_url.to_string(),
        resolved_url: base_url.to_string(),
        kind: SourceKind::PlatformHtml,
        title,
        default_ext,
        streams,
        subtitles,
        chapters,
        user_agent_override: client_ua.map(ToString::to_string),
    }))
}

fn parse_player_format(
    fmt: &Value,
    base_url: &Url,
    is_muxed: bool,
    idx: usize,
) -> Option<MediaStream> {
    let raw_stream_url = fmt.get("url").and_then(Value::as_str)?;
    let joined = base_url
        .join(raw_stream_url)
        .map(|u| u.to_string())
        .unwrap_or_else(|_| raw_stream_url.to_string());
    let mime = fmt
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("video/mp4");

    let is_audio = mime.starts_with("audio/");
    let container = if mime.contains("webm") {
        "webm"
    } else if is_audio && mime.contains("mp4") {
        "m4a"
    } else {
        "mp4"
    };

    let kind = if is_muxed {
        StreamKind::VideoAudio
    } else if is_audio {
        StreamKind::Audio
    } else {
        StreamKind::Video
    };

    let codecs = mime
        .split("codecs=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .map(ToString::to_string);
    let total_bytes = fmt
        .get("contentLength")
        .and_then(Value::as_u64)
        .or_else(|| {
            fmt.get("contentLength")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<u64>().ok())
        });
    let bandwidth_bps = fmt
        .get("bitrate")
        .and_then(Value::as_u64)
        .or_else(|| {
            fmt.get("bitrate")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<u64>().ok())
        })
        .or_else(|| fmt.get("averageBitrate").and_then(Value::as_u64))
        .or_else(|| {
            fmt.get("averageBitrate")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<u64>().ok())
        });
    let itag = fmt
        .get("itag")
        .and_then(Value::as_u64)
        .map(|id| format!("itag-{id}"))
        .unwrap_or_else(|| format!("yt-{idx}"));

    Some(MediaStream {
        id: itag,
        kind,
        container: container.to_string(),
        width: fmt.get("width").and_then(Value::as_u64).map(|v| v as u32),
        height: fmt.get("height").and_then(Value::as_u64).map(|v| v as u32),
        bandwidth_bps,
        codecs,
        frame_rate: fmt
            .get("fps")
            .and_then(Value::as_u64)
            .map(|f| f.to_string()),
        language: extract_audio_language(fmt),
        init_byte_range: None,
        payload: StreamPayload::DirectHttp {
            url: joined,
            total_bytes,
            accept_ranges: total_bytes.is_some(),
            etag: None,
            last_modified: None,
        },
    })
}

pub fn extract_balanced_json_after(html: &str, marker: &str) -> Option<String> {
    let idx = html.find(marker)?;
    let after = &html[idx + marker.len()..];
    extract_balanced_json_from_slice(after)
}

pub fn extract_balanced_json_from_slice(slice: &str) -> Option<String> {
    let brace_rel = slice.find('{')?;
    let json_slice = &slice[brace_rel..];

    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    for (i, ch) in json_slice.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(json_slice[..=i].to_string());
                }
            }
            _ => {}
        }
    }
    None
}

fn is_dubbed_audio_track(fmt: &Value) -> bool {
    if fmt
        .pointer("/audioTrack/isAutoDubbed")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return true;
    }
    if let Some(id) = fmt.pointer("/audioTrack/id").and_then(Value::as_str) {
        let lower = id.to_ascii_lowercase();
        if lower.ends_with(".3") || lower.contains("dub") {
            return true;
        }
    }
    if let Some(display) = fmt
        .pointer("/audioTrack/displayName")
        .and_then(Value::as_str)
    {
        let lower = display.to_ascii_lowercase();
        if lower.contains("dubbed") || lower.contains("dublaj") || lower.contains("auto-dub") {
            return true;
        }
    }
    false
}

fn is_original_audio_track(fmt: &Value) -> bool {
    if let Some(display) = fmt
        .pointer("/audioTrack/displayName")
        .and_then(Value::as_str)
    {
        let lower = display.to_ascii_lowercase();
        if lower.contains("original") || lower.contains("orijinal") {
            return true;
        }
    }
    if let Some(id) = fmt.pointer("/audioTrack/id").and_then(Value::as_str)
        && id.ends_with(".4")
    {
        return true;
    }
    false
}

fn extract_audio_language(fmt: &Value) -> Option<String> {
    let base_lang = if let Some(id) = fmt.pointer("/audioTrack/id").and_then(Value::as_str) {
        let lang = id.split('.').next().unwrap_or(id).trim();
        (!lang.is_empty()).then(|| lang.to_string())
    } else if let Some(code) = fmt.get("languageCode").and_then(Value::as_str) {
        let lang = code.trim();
        (!lang.is_empty()).then(|| lang.to_string())
    } else if let Some(display) = fmt
        .pointer("/audioTrack/displayName")
        .and_then(Value::as_str)
    {
        let lang = display.split_whitespace().next().unwrap_or(display).trim();
        (!lang.is_empty()).then(|| lang.to_ascii_lowercase())
    } else {
        None
    };

    if let Some(lang) = base_lang {
        if is_original_audio_track(fmt) {
            return Some(format!("{lang}-orig"));
        }
        if is_dubbed_audio_track(fmt) {
            return Some(format!("{lang}-dub"));
        }
        return Some(lang);
    }
    None
}

pub fn parse_youtube_chapters(root: &Value) -> Vec<Chapter> {
    let total_dur = root
        .pointer("/videoDetails/lengthSeconds")
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        })
        .unwrap_or(0.0);

    let mut raw: Vec<(String, f64)> = Vec::new();

    // 1. Check markersMap (top-level or nested under playerOverlays)
    let marker_arrays = [
        root.get("markersMap").and_then(Value::as_array),
        root.pointer(
            "/playerOverlays/playerOverlayRenderer/decoratedPlayerBarRenderer/decoratedPlayerBarRenderer/playerBar/multiMarkersPlayerBarRenderer/markersMap",
        )
        .and_then(Value::as_array),
    ];

    for arr in marker_arrays.into_iter().flatten() {
        for entry in arr {
            let key = entry.get("key").and_then(Value::as_str).unwrap_or("");
            if !matches!(
                key,
                "DESCRIPTION_CHAPTERS" | "AUTO_CHAPTERS" | "MACRO_MARKERS"
            ) && !key.is_empty()
            {
                continue;
            }
            if let Some(chaps) = entry.pointer("/value/chapters").and_then(Value::as_array) {
                for ch in chaps {
                    let renderer = ch.get("chapterRenderer").unwrap_or(ch);
                    let title = renderer
                        .pointer("/title/simpleText")
                        .or_else(|| renderer.pointer("/title/runs/0/text"))
                        .and_then(Value::as_str)
                        .unwrap_or("Chapter")
                        .trim()
                        .to_string();
                    let start_ms = renderer
                        .get("timeRangeStartMillis")
                        .and_then(|v| {
                            v.as_f64()
                                .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
                        })
                        .unwrap_or(0.0);
                    let start_s = (start_ms / 1000.0).max(0.0);
                    if total_dur <= 0.0 || start_s < total_dur {
                        raw.push((title, start_s));
                    }
                }
            }
            if !raw.is_empty() {
                break;
            }
        }
        if !raw.is_empty() {
            break;
        }
    }

    // 2. Fallback: parse timestamp lines from shortDescription
    if raw.is_empty()
        && let Some(desc) = root
            .pointer("/videoDetails/shortDescription")
            .and_then(Value::as_str)
    {
        for line in desc.lines() {
            if let Some((ts_s, title)) = parse_description_chapter_line(line)
                && (total_dur <= 0.0 || ts_s < total_dur)
            {
                raw.push((title, ts_s));
            }
        }
    }

    if raw.is_empty() {
        return Vec::new();
    }

    raw.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    raw.dedup_by(|a, b| (a.1 - b.1).abs() < 0.001);

    let mut chapters = Vec::with_capacity(raw.len());
    for i in 0..raw.len() {
        let (ref title, start_s) = raw[i];
        let end_s = if i + 1 < raw.len() {
            raw[i + 1].1.max(start_s)
        } else if total_dur > start_s {
            total_dur
        } else {
            start_s + 60.0
        };
        chapters.push(Chapter {
            title: title.clone(),
            start_seconds: start_s,
            end_seconds: end_s,
        });
    }
    chapters
}

fn parse_description_chapter_line(line: &str) -> Option<(f64, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let first = parts.next()?.trim_matches(['(', ')', '[', ']', '-']);
    let rest = parts
        .next()?
        .trim_start_matches(['-', '–', '—', ':', ' '])
        .trim();
    if rest.is_empty() || !first.contains(':') {
        return None;
    }
    let secs = parse_timestamp_seconds(first)?;
    Some((secs, rest.to_string()))
}

pub fn parse_timestamp_seconds(input: &str) -> Option<f64> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    let parts: Vec<&str> = s.split(':').collect();
    let total = match parts.len() {
        1 => parts[0].parse::<f64>().ok()?,
        2 => {
            let m = parts[0].parse::<f64>().ok()?;
            let sec = parts[1].parse::<f64>().ok()?;
            m * 60.0 + sec
        }
        3 => {
            let h = parts[0].parse::<f64>().ok()?;
            let m = parts[1].parse::<f64>().ok()?;
            let sec = parts[2].parse::<f64>().ok()?;
            h * 3600.0 + m * 60.0 + sec
        }
        _ => return None,
    };
    if total.is_finite() && total >= 0.0 {
        Some(total)
    } else {
        None
    }
}

/// Converts subtitle text (YouTube XML `<transcript>` / `<timedtext>` or WebVTT) into the target format (`vtt`, `srt`, `sbv`).
pub fn convert_subtitle_payload(body: &str, target_format: &str) -> String {
    let fmt = target_format.trim().to_ascii_lowercase();
    let trimmed = body.trim();
    let is_xml = trimmed.starts_with("<?xml")
        || trimmed.starts_with("<transcript")
        || trimmed.starts_with("<timedtext");

    if !is_xml {
        if fmt == "vtt" && trimmed.starts_with("WEBVTT") {
            return body.to_string();
        }
        if fmt == "srt" && !trimmed.starts_with("WEBVTT") && trimmed.contains("-->") {
            return body.to_string();
        }
        // Convert simple WebVTT cues to SRT or SBV if requested
        if trimmed.starts_with("WEBVTT") && (fmt == "srt" || fmt == "sbv") {
            let cues = parse_vtt_cues(trimmed);
            if !cues.is_empty() {
                return render_cues(&cues, &fmt);
            }
        }
        return body.to_string();
    }

    let cues = parse_xml_timedtext_cues(trimmed);
    render_cues(&cues, &fmt)
}

fn parse_xml_timedtext_cues(xml: &str) -> Vec<(u64, u64, String)> {
    use quick_xml::events::Event;
    use quick_xml::reader::Reader;

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut cues = Vec::new();
    let mut current_range: Option<(u64, u64)> = None;
    let mut current_text = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = e.name();
                if name.as_ref() == b"text" || name.as_ref() == b"p" {
                    let mut start_ms = None;
                    let mut dur_ms = None;
                    for attr in e.attributes().flatten() {
                        let key = attr.key.as_ref();
                        let val = String::from_utf8_lossy(&attr.value);
                        if key == b"start" {
                            start_ms = val.parse::<f64>().ok().map(|s| (s * 1000.0).round() as u64);
                        } else if key == b"dur" {
                            dur_ms = val.parse::<f64>().ok().map(|d| (d * 1000.0).round() as u64);
                        } else if key == b"t" {
                            start_ms = val.parse::<u64>().ok();
                        } else if key == b"d" {
                            dur_ms = val.parse::<u64>().ok();
                        }
                    }
                    if let Some(s) = start_ms {
                        let d = dur_ms.unwrap_or(2500);
                        current_range = Some((s, s + d));
                        current_text.clear();
                    }
                }
            }
            Ok(Event::Text(t)) => {
                if current_range.is_some() {
                    let raw = String::from_utf8_lossy(t.as_ref());
                    current_text.push_str(&unescape_xml_entities(&raw));
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                if (name.as_ref() == b"text" || name.as_ref() == b"p")
                    && let Some((s, end)) = current_range.take()
                {
                    let clean = current_text.trim().to_string();
                    if !clean.is_empty() {
                        cues.push((s, end, clean));
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    cues
}

fn parse_vtt_cues(vtt: &str) -> Vec<(u64, u64, String)> {
    let mut cues = Vec::new();
    for block in vtt.split("\n\n") {
        let mut lines = block.lines();
        let Some(first) = lines.next() else {
            continue;
        };
        let ts_line = if first.contains("-->") {
            first
        } else {
            let Some(second) = lines.next() else {
                continue;
            };
            if !second.contains("-->") {
                continue;
            }
            second
        };
        let Some((a, b)) = ts_line.split_once("-->") else {
            continue;
        };
        let Some(start_s) = parse_timestamp_seconds(a.trim()) else {
            continue;
        };
        let end_token = b.split_whitespace().next().unwrap_or("");
        let Some(end_s) = parse_timestamp_seconds(end_token) else {
            continue;
        };
        let text: String = lines.collect::<Vec<_>>().join("\n");
        if !text.trim().is_empty() {
            cues.push((
                (start_s * 1000.0).round() as u64,
                (end_s * 1000.0).round() as u64,
                text,
            ));
        }
    }
    cues
}

fn render_cues(cues: &[(u64, u64, String)], fmt: &str) -> String {
    match fmt {
        "srt" => {
            let mut out = String::new();
            for (idx, (start_ms, end_ms, text)) in cues.iter().enumerate() {
                out.push_str(&format!(
                    "{}\n{} --> {}\n{}\n\n",
                    idx + 1,
                    fmt_ts(*start_ms, ','),
                    fmt_ts(*end_ms, ','),
                    text
                ));
            }
            out
        }
        "sbv" => {
            let mut out = String::new();
            for (start_ms, end_ms, text) in cues {
                out.push_str(&format!(
                    "{},{}\n{}\n\n",
                    fmt_ts(*start_ms, '.'),
                    fmt_ts(*end_ms, '.'),
                    text
                ));
            }
            out
        }
        _ => {
            let mut out = String::from("WEBVTT\n\n");
            for (start_ms, end_ms, text) in cues {
                out.push_str(&format!(
                    "{} --> {}\n{}\n\n",
                    fmt_ts(*start_ms, '.'),
                    fmt_ts(*end_ms, '.'),
                    text
                ));
            }
            out
        }
    }
}

fn fmt_ts(ms: u64, sep: char) -> String {
    let hours = ms / 3_600_000;
    let minutes = (ms % 3_600_000) / 60_000;
    let seconds = (ms % 60_000) / 1_000;
    let millis = ms % 1_000;
    format!("{hours:02}:{minutes:02}:{seconds:02}{sep}{millis:03}")
}

fn unescape_xml_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_innertube_clients_omit_visitor_data_by_default_and_include_web_third_party() {
        let vr = InnertubeClient::AndroidVr.client_context(None);
        assert_eq!(vr["clientName"], "ANDROID_VR");
        assert_eq!(vr["clientVersion"], "1.65.10");
        assert_eq!(InnertubeClient::AndroidVr.client_id(), "28");
        assert!(vr.get("visitorData").is_none());

        let ios = InnertubeClient::Ios.client_context(None);
        assert_eq!(ios["clientName"], "IOS");
        assert_eq!(InnertubeClient::Ios.client_id(), "5");
        assert!(ios.get("visitorData").is_none());

        let android = InnertubeClient::Android.client_context(None);
        assert_eq!(android["clientName"], "ANDROID");
        assert_eq!(InnertubeClient::Android.client_id(), "3");
        assert!(android.get("visitorData").is_none());

        let web_embed = InnertubeClient::WebEmbedded.client_context(None);
        assert_eq!(web_embed["clientName"], "WEB_EMBEDDED_PLAYER");
        assert_eq!(InnertubeClient::WebEmbedded.client_id(), "56");
        assert!(InnertubeClient::WebEmbedded.third_party().is_some());
        assert!(InnertubeClient::WebEmbedded.origin_referer().is_some());

        let tv = InnertubeClient::TvHtml5.client_context(None);
        assert_eq!(tv["clientName"], "TVHTML5");
        assert_eq!(InnertubeClient::TvHtml5.client_id(), "7");
        assert!(InnertubeClient::TvHtml5.origin_referer().is_some());
    }
}
