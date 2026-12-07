pub mod master_playlist;
pub mod media_playlist;
pub mod parser;

use std::collections::{HashMap, HashSet};

use url::Url;

use crate::domain::media_source::{MediaSource, SourceKind};
use crate::domain::stream::{MediaStream, StreamKind, StreamPayload};
use crate::error::{RuviError, RuviResult};
use crate::resolver::ResolveContext;

pub const MAX_HLS_DEPTH: u8 = 3;

pub async fn resolve_hls(
    ctx: &ResolveContext,
    original_url: &str,
    playlist_url: &Url,
    body: &str,
    depth: u8,
) -> RuviResult<MediaSource> {
    if depth > MAX_HLS_DEPTH {
        return Err(RuviError::Unsupported(format!(
            "HLS playlist recursion depth exceeded maximum ({MAX_HLS_DEPTH})"
        )));
    }

    if !body.contains("#EXTM3U") {
        return Err(RuviError::Unsupported(
            "invalid HLS playlist: missing #EXTM3U header".to_string(),
        ));
    }

    if master_playlist::is_master_playlist(body) {
        let parsed =
            master_playlist::parse_master_playlist_detailed(original_url, playlist_url, body)?;
        let mut source = parsed.source;
        if parsed.audio_renditions.is_empty() {
            return Ok(source);
        }

        let mut probed_audio: HashMap<String, Option<media_playlist::ParsedMediaPlaylist>> =
            HashMap::new();
        let mut fmp4_audio_groups: HashSet<String> = HashSet::new();
        for rend in &parsed.audio_renditions {
            if !probed_audio.contains_key(&rend.uri) {
                let res = fetch_and_parse_media_playlist(ctx, &rend.uri).await.ok();
                probed_audio.insert(rend.uri.clone(), res);
            }
            if probed_audio
                .get(&rend.uri)
                .and_then(|o| o.as_ref())
                .is_some_and(|p| p.container_ext == "mp4")
            {
                fmp4_audio_groups.insert(rend.group_id.clone());
            }
        }

        if fmp4_audio_groups.is_empty() {
            return Ok(source);
        }

        let mut confirmed_groups: HashSet<String> = HashSet::new();
        for (idx, stream) in source.streams.iter_mut().enumerate() {
            let Some(group_id) = parsed
                .variant_audio_groups
                .get(idx)
                .and_then(|g| g.as_ref())
            else {
                continue;
            };
            if !fmp4_audio_groups.contains(group_id) {
                continue;
            }
            let StreamPayload::Hls { playlist_url, .. } = &stream.payload else {
                continue;
            };
            if let Ok(v_parsed) = fetch_and_parse_media_playlist(ctx, playlist_url).await
                && v_parsed.container_ext == "mp4"
            {
                stream.kind = StreamKind::Video;
                stream.container = "mp4".to_string();
                stream.init_byte_range = v_parsed.init_byte_range;
                stream.payload = StreamPayload::Hls {
                    playlist_url: playlist_url.clone(),
                    init_segment_url: v_parsed.init_segment_url,
                    segments: v_parsed.segments,
                    is_vod: v_parsed.is_vod,
                };
                confirmed_groups.insert(group_id.clone());
                source.default_ext = "mp4".to_string();
            }
        }

        if !confirmed_groups.is_empty() {
            let mut seen_audio: HashSet<(String, Option<String>)> = HashSet::new();
            let mut audio_idx = 0usize;
            for rend in &parsed.audio_renditions {
                if !confirmed_groups.contains(&rend.group_id) {
                    continue;
                }
                let Some(Some(a_parsed)) = probed_audio.get(&rend.uri) else {
                    continue;
                };
                if a_parsed.container_ext != "mp4" {
                    continue;
                }
                if !seen_audio.insert((rend.uri.clone(), rend.language.clone())) {
                    continue;
                }
                source.streams.push(MediaStream {
                    id: format!("hls-audio-{audio_idx}"),
                    kind: StreamKind::Audio,
                    container: "m4a".to_string(),
                    width: None,
                    height: None,
                    bandwidth_bps: rend.is_default.then_some(1),
                    codecs: None,
                    frame_rate: None,
                    language: rend.language.clone(),
                    init_byte_range: a_parsed.init_byte_range,
                    payload: StreamPayload::Hls {
                        playlist_url: rend.uri.clone(),
                        init_segment_url: a_parsed.init_segment_url.clone(),
                        segments: a_parsed.segments.clone(),
                        is_vod: a_parsed.is_vod,
                    },
                });
                audio_idx += 1;
            }
        }

        Ok(source)
    } else {
        let parsed = media_playlist::parse_media_playlist(playlist_url, body)?;
        let title = derive_hls_title(playlist_url);
        let stream = media_playlist::build_single_stream(playlist_url, &parsed);
        Ok(MediaSource {
            url: original_url.to_string(),
            resolved_url: playlist_url.to_string(),
            kind: SourceKind::HlsVod,
            title,
            default_ext: stream.container.clone(),
            streams: vec![stream],
            subtitles: Vec::new(),
            chapters: Vec::new(),
            user_agent_override: None,
        })
    }
}

pub async fn fetch_and_parse_media_playlist(
    ctx: &ResolveContext,
    playlist_url: &str,
) -> RuviResult<media_playlist::ParsedMediaPlaylist> {
    let (body, final_url, _) = ctx.fetch_text_limited(playlist_url).await?;
    if !body.contains("#EXTM3U") {
        return Err(RuviError::Unsupported(
            "invalid HLS media playlist: missing #EXTM3U header".to_string(),
        ));
    }
    media_playlist::parse_media_playlist(&final_url, &body)
}

pub fn derive_hls_title(url: &Url) -> String {
    url.path_segments()
        .and_then(|mut segs| segs.rfind(|s| !s.is_empty()))
        .and_then(|name| name.strip_suffix(".m3u8").or(Some(name)))
        .filter(|s| !s.is_empty())
        .unwrap_or("hls_stream")
        .to_string()
}
