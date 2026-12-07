use std::cmp::Reverse;
use std::collections::HashSet;

use crate::domain::stream::{MediaStream, StreamKind, StreamPayload};
use crate::error::{RuviError, RuviResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadCandidate<'a> {
    Single(&'a MediaStream),
    Dual {
        video: &'a MediaStream,
        audio: &'a MediaStream,
    },
}

pub fn select_stream<'a>(streams: &'a [MediaStream], spec: &str) -> RuviResult<&'a MediaStream> {
    select_stream_with_lang(streams, spec, None)
}

/// Splits composite `primary|fallback` specs. Returns the effective spec for `streams`:
/// primary when it names an existing stream ID, otherwise fallback with the `:container` suffix removed.
/// Also returns the optional container preference.
fn resolve_composite_spec<'s>(
    streams: &[MediaStream],
    spec: &'s str,
) -> (&'s str, Option<&'s str>) {
    let trimmed = spec.trim();
    let Some((primary, fallback)) = trimmed.split_once('|') else {
        return split_container(trimmed);
    };
    let primary = primary.trim();
    if streams.iter().any(|s| s.id.eq_ignore_ascii_case(primary)) {
        return (primary, None);
    }
    split_container(fallback.trim())
}

fn split_container(spec: &str) -> (&str, Option<&str>) {
    match spec.split_once(':') {
        Some((base, cont))
            if cont.eq_ignore_ascii_case("mp4") || cont.eq_ignore_ascii_case("webm") =>
        {
            (base.trim(), Some(cont.trim()))
        }
        _ => (spec, None),
    }
}

fn audio_origin_priority(a: &MediaStream) -> u32 {
    let Some(lang) = a.language.as_deref() else {
        return 2;
    };
    let lower = lang.to_ascii_lowercase();
    if lower.ends_with("-orig") {
        3
    } else if lower.ends_with("-dub") {
        0
    } else {
        2
    }
}

fn lang_matches(stream_lang: &str, requested: &str) -> bool {
    let s = stream_lang
        .trim()
        .trim_end_matches("-orig")
        .trim_end_matches("-dub");
    let r = requested.trim();
    if r.is_empty() {
        return false;
    }
    s.eq_ignore_ascii_case(r)
        || s.to_ascii_lowercase()
            .starts_with(&format!("{}-", r.to_ascii_lowercase()))
        || s.to_ascii_lowercase().starts_with(&r.to_ascii_lowercase())
}

pub fn select_stream_with_lang<'a>(
    streams: &'a [MediaStream],
    spec: &str,
    audio_lang: Option<&str>,
) -> RuviResult<&'a MediaStream> {
    let (spec, _container_pref) = resolve_composite_spec(streams, spec);
    if streams.is_empty() {
        return Err(RuviError::Unsupported(
            "no downloadable streams found in media source".to_string(),
        ));
    }

    if let Some(lang) = audio_lang {
        let lang_audio: Vec<&MediaStream> = streams
            .iter()
            .filter(|s| {
                (s.kind == StreamKind::Audio || s.kind == StreamKind::VideoAudio)
                    && s.language.as_deref().is_some_and(|l| lang_matches(l, lang))
            })
            .collect();
        if !lang_audio.is_empty() {
            return lang_audio
                .into_iter()
                .max_by_key(|s| (audio_origin_priority(s), s.bandwidth_bps.unwrap_or(0)))
                .ok_or_else(|| RuviError::Unsupported("no stream available".to_string()));
        }
    }

    let trimmed = spec.trim();
    if trimmed.eq_ignore_ascii_case("bestaudio")
        || trimmed.eq_ignore_ascii_case("audio")
        || trimmed.eq_ignore_ascii_case("m4a")
        || trimmed.eq_ignore_ascii_case("bestaudio[m4a]")
        || trimmed.eq_ignore_ascii_case("opus")
        || trimmed.eq_ignore_ascii_case("webm-audio")
    {
        let audios: Vec<&MediaStream> = streams
            .iter()
            .filter(|s| s.kind == StreamKind::Audio || s.kind == StreamKind::VideoAudio)
            .collect();
        let want_opus =
            trimmed.eq_ignore_ascii_case("opus") || trimmed.eq_ignore_ascii_case("webm-audio");
        // Prefer pure Audio streams first (especially m4a/mp4a for M4A compatibility),
        // then fall back to VideoAudio only if no pure Audio stream exists.
        let audio_only: Vec<&MediaStream> = audios
            .iter()
            .copied()
            .filter(|s| s.kind == StreamKind::Audio)
            .collect();
        let audio_pool = if audio_only.is_empty() {
            audios
        } else {
            audio_only
        };

        if want_opus {
            if let Some(best_opus) = audio_pool
                .iter()
                .copied()
                .filter(|s| {
                    s.container.eq_ignore_ascii_case("webm")
                        || s.codecs
                            .as_deref()
                            .is_some_and(|c| c.to_ascii_lowercase().contains("opus"))
                })
                .max_by_key(|s| (audio_origin_priority(s), s.bandwidth_bps.unwrap_or(0)))
            {
                return Ok(best_opus);
            }
        }
        // Prefer original (non-dubbed) m4a / mp4a / AAC audio streams first, then highest bandwidth
        if let Some(best_m4a) = audio_pool
            .iter()
            .copied()
            .filter(|s| {
                s.container.eq_ignore_ascii_case("m4a") || s.container.eq_ignore_ascii_case("mp4")
            })
            .max_by_key(|s| (audio_origin_priority(s), s.bandwidth_bps.unwrap_or(0)))
        {
            return Ok(best_m4a);
        }
        return audio_pool
            .into_iter()
            .max_by_key(|s| (audio_origin_priority(s), s.bandwidth_bps.unwrap_or(0)))
            .ok_or_else(|| RuviError::Unsupported("no audio stream available".to_string()));
    }

    // For automatic selection (`best` / `worst`), prefer muxed VideoAudio streams when available
    // so downloads contain both video and audio without requiring external muxing.
    let combined: Vec<&MediaStream> = streams
        .iter()
        .filter(|s| s.kind == crate::domain::stream::StreamKind::VideoAudio)
        .collect();
    let pool: Vec<&MediaStream> = if combined.is_empty() {
        streams.iter().collect()
    } else {
        combined
    };

    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("best") {
        return pool
            .into_iter()
            .max_by_key(|s| (s.height.unwrap_or(0), s.bandwidth_bps.unwrap_or(0)))
            .ok_or_else(|| RuviError::Unsupported("no stream available".to_string()));
    }

    if trimmed.eq_ignore_ascii_case("worst") {
        return pool
            .into_iter()
            .min_by_key(|s| {
                (
                    s.height.unwrap_or(u32::MAX),
                    s.bandwidth_bps.unwrap_or(u64::MAX),
                )
            })
            .ok_or_else(|| RuviError::Unsupported("no stream available".to_string()));
    }

    if trimmed.eq_ignore_ascii_case("h264") || trimmed.eq_ignore_ascii_case("mp4-h264") {
        if let Some(avc) = streams
            .iter()
            .filter(|s| s.kind == StreamKind::VideoAudio || s.kind == StreamKind::Video)
            .filter(|s| {
                s.codecs.as_deref().is_some_and(|c| {
                    let lower = c.to_ascii_lowercase();
                    lower.contains("avc") || lower.contains("h264")
                })
            })
            .max_by_key(|s| (s.height.unwrap_or(0), s.bandwidth_bps.unwrap_or(0)))
        {
            return Ok(avc);
        }
        return pool
            .into_iter()
            .max_by_key(|s| (s.height.unwrap_or(0), s.bandwidth_bps.unwrap_or(0)))
            .ok_or_else(|| RuviError::Unsupported("no stream available".to_string()));
    }

    // Match explicit ID first across all streams
    if let Some(exact) = streams.iter().find(|s| s.id.eq_ignore_ascii_case(trimmed)) {
        return Ok(exact);
    }

    // Match resolution selector like "1080p", "720p", "480p", "720" (prefer VideoAudio first, and MP4 over WebM at same height)
    let digits = trimmed.trim_end_matches(['p', 'P']);
    let mp4_pref_score = |s: &MediaStream| -> (u32, u64) {
        let is_mp4 = u32::from(s.container.eq_ignore_ascii_case("mp4"));
        (is_mp4, s.bandwidth_bps.unwrap_or(0))
    };
    if let Ok(target_height) = digits.parse::<u32>() {
        if let Some(exact_h) = pool
            .iter()
            .copied()
            .filter(|s| s.height == Some(target_height))
            .max_by_key(|s| mp4_pref_score(s))
        {
            return Ok(exact_h);
        }
        if let Some(exact_any) = streams
            .iter()
            .filter(|s| s.height == Some(target_height))
            .max_by_key(|s| mp4_pref_score(s))
        {
            return Ok(exact_any);
        }
        // Fallback to highest stream <= target height
        if let Some(le_h) = pool
            .iter()
            .copied()
            .filter(|s| s.height.is_some_and(|h| h <= target_height))
            .max_by_key(|s| (s.height.unwrap_or(0), mp4_pref_score(s)))
        {
            return Ok(le_h);
        }
    }

    Err(RuviError::InvalidArgument(format!(
        "no stream matching format selector '{spec}'"
    )))
}

/// Selects a separate video and audio stream pair for DASH / adaptive media.
///
/// Returns:
/// - `Some((video, audio))` if an adaptive video stream matches the spec and has a compatible audio stream.
/// - `None` if the matching stream is already muxed `VideoAudio` (preserving single-stream downloading),
///   or if no audio stream exists.
pub fn select_stream_pair<'a>(
    streams: &'a [MediaStream],
    spec: &str,
) -> Option<(&'a MediaStream, &'a MediaStream)> {
    select_stream_pair_with_lang(streams, spec, None)
}

pub fn select_stream_pair_with_lang<'a>(
    streams: &'a [MediaStream],
    spec: &str,
    audio_lang: Option<&str>,
) -> Option<(&'a MediaStream, &'a MediaStream)> {
    if streams.is_empty() {
        return None;
    }

    let (trimmed, container_pref) = resolve_composite_spec(streams, spec);

    // 1. Check if user specified an explicit stream ID
    if let Some(exact) = streams.iter().find(|s| s.id.eq_ignore_ascii_case(trimmed)) {
        if exact.kind == StreamKind::VideoAudio {
            return None;
        }
        if exact.kind == StreamKind::Video {
            let audio = find_best_audio_with_lang(streams, exact, audio_lang)?;
            return Some((exact, audio));
        }
        return None;
    }

    // 2. "worst" selection is handled by single-stream
    if trimmed.eq_ignore_ascii_case("worst") {
        return None;
    }

    // 3. Collect video candidates
    let video_candidates: Vec<&MediaStream> = streams
        .iter()
        .filter(|s| s.kind == StreamKind::Video || s.kind == StreamKind::VideoAudio)
        .collect();

    if video_candidates.is_empty() {
        return None;
    }

    let clean = trimmed.to_ascii_lowercase();
    let prefer_60 = clean.contains("60");

    let video_score = |s: &MediaStream| -> (u32, u32, u32, u64) {
        let h = s.height.unwrap_or(0);
        let fps = s
            .frame_rate
            .as_deref()
            .and_then(|f| f.parse::<u32>().ok())
            .unwrap_or(30);
        let fps_match = if prefer_60 {
            if fps >= 60 { 2 } else { 1 }
        } else {
            1
        };
        let is_mp4 = u32::from(s.container.eq_ignore_ascii_case("mp4"));
        let format_pref = if container_pref.is_some() { 1 } else { is_mp4 };
        (h, fps_match, format_pref, s.bandwidth_bps.unwrap_or(0))
    };

    let selected_video: &MediaStream = if clean.is_empty() || clean == "best" {
        video_candidates
            .into_iter()
            .max_by_key(|s| video_score(s))?
    } else if clean == "h264" || clean == "mp4-h264" {
        video_candidates
            .iter()
            .copied()
            .filter(|s| {
                s.codecs.as_deref().is_some_and(|c| {
                    let lower = c.to_ascii_lowercase();
                    lower.contains("avc") || lower.contains("h264")
                })
            })
            .max_by_key(|s| video_score(s))
            .or_else(|| {
                video_candidates
                    .iter()
                    .copied()
                    .filter(|s| s.container.eq_ignore_ascii_case("mp4"))
                    .max_by_key(|s| video_score(s))
            })?
    } else {
        let target_height = if clean.starts_with("4k") || clean.starts_with("uhd") {
            Some(2160)
        } else if clean.starts_with("8k") {
            Some(4320)
        } else {
            let digits: String = clean.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u32>().ok()
        };

        let target_h = target_height?;
        {
            // Find exact height match (preferring requested container if given)
            let exact_h = container_pref
                .and_then(|cont| {
                    video_candidates
                        .iter()
                        .copied()
                        .filter(|s| {
                            s.height == Some(target_h) && s.container.eq_ignore_ascii_case(cont)
                        })
                        .max_by_key(|s| video_score(s))
                })
                .or_else(|| {
                    video_candidates
                        .iter()
                        .copied()
                        .filter(|s| s.height == Some(target_h))
                        .max_by_key(|s| video_score(s))
                });

            if let Some(v) = exact_h {
                v
            } else {
                // Fallback to highest <= target_height
                let le_h = video_candidates
                    .iter()
                    .copied()
                    .filter(|s| s.height.is_some_and(|h| h <= target_h))
                    .max_by_key(|s| video_score(s));
                if let Some(v) = le_h {
                    v
                } else {
                    video_candidates
                        .into_iter()
                        .max_by_key(|s| video_score(s))?
                }
            }
        }
    };

    // If the selected stream is already muxed VideoAudio, do not dual-stream
    if selected_video.kind == StreamKind::VideoAudio {
        return None;
    }
    if selected_video.kind != StreamKind::Video {
        return None;
    }

    let best_audio = find_best_audio_with_lang(streams, selected_video, audio_lang)?;
    Some((selected_video, best_audio))
}

fn find_best_audio_with_lang<'a>(
    streams: &'a [MediaStream],
    video: &MediaStream,
    audio_lang: Option<&str>,
) -> Option<&'a MediaStream> {
    let all_audio: Vec<&MediaStream> = streams
        .iter()
        .filter(|s| s.kind == StreamKind::Audio)
        .collect();

    if all_audio.is_empty() {
        return None;
    }

    let lang_filtered: Vec<&MediaStream> = if let Some(lang) = audio_lang {
        let matched: Vec<&MediaStream> = all_audio
            .iter()
            .copied()
            .filter(|a| a.language.as_deref().is_some_and(|l| lang_matches(l, lang)))
            .collect();
        if matched.is_empty() {
            all_audio
        } else {
            matched
        }
    } else {
        all_audio
    };

    let audio_pool = lang_filtered;

    let is_non_drc = |a: &MediaStream| -> u32 {
        match &a.payload {
            crate::domain::stream::StreamPayload::DirectHttp { url, .. } => {
                u32::from(!url.contains("xtags=drc"))
            }
            _ => 1,
        }
    };
    let is_webm = video.container.eq_ignore_ascii_case("webm");
    let compatible_audio = audio_pool
        .iter()
        .copied()
        .filter(|a| {
            if is_webm {
                a.container.eq_ignore_ascii_case("webm")
                    || a.codecs
                        .as_deref()
                        .is_some_and(|c| c.to_ascii_lowercase().contains("opus"))
            } else {
                a.container.eq_ignore_ascii_case("m4a")
                    || a.container.eq_ignore_ascii_case("mp4")
                    || a.codecs
                        .as_deref()
                        .is_some_and(|c| c.to_ascii_lowercase().contains("mp4a"))
            }
        })
        .max_by_key(|a| {
            (
                audio_origin_priority(a),
                is_non_drc(a),
                a.bandwidth_bps.unwrap_or(0),
            )
        });

    compatible_audio.or_else(|| {
        audio_pool.into_iter().max_by_key(|a| {
            (
                audio_origin_priority(a),
                is_non_drc(a),
                a.bandwidth_bps.unwrap_or(0),
            )
        })
    })
}

fn is_non_drc(a: &MediaStream) -> u32 {
    match &a.payload {
        StreamPayload::DirectHttp { url, .. } => u32::from(!url.contains("xtags=drc")),
        _ => 1,
    }
}

fn is_aac_audio(s: &MediaStream) -> bool {
    s.container.eq_ignore_ascii_case("m4a")
        || s.container.eq_ignore_ascii_case("mp4")
        || s.codecs
            .as_deref()
            .is_some_and(|c| c.to_ascii_lowercase().contains("mp4a"))
}

fn is_opus_audio(s: &MediaStream) -> bool {
    s.container.eq_ignore_ascii_case("webm")
        || s.codecs
            .as_deref()
            .is_some_and(|c| c.to_ascii_lowercase().contains("opus"))
}

fn audio_sort_key(s: &MediaStream, audio_lang: Option<&str>) -> (u32, u32, u32, u64) {
    let lang_match = audio_lang
        .map(|req| u32::from(s.language.as_deref().is_some_and(|l| lang_matches(l, req))))
        .unwrap_or(0);
    (
        lang_match,
        audio_origin_priority(s),
        is_non_drc(s),
        s.bandwidth_bps.unwrap_or(0),
    )
}

fn push_unique_candidate<'a>(
    out: &mut Vec<DownloadCandidate<'a>>,
    seen: &mut HashSet<(String, Option<String>)>,
    cand: DownloadCandidate<'a>,
) {
    let key = match cand {
        DownloadCandidate::Single(s) => (s.id.clone(), None),
        DownloadCandidate::Dual { video, audio } => (video.id.clone(), Some(audio.id.clone())),
    };
    if seen.insert(key) {
        out.push(cand);
    }
}

fn compatible_audios_for_video<'a>(
    streams: &'a [MediaStream],
    video: &MediaStream,
    audio_lang: Option<&str>,
) -> Vec<&'a MediaStream> {
    let all_audio: Vec<&MediaStream> = streams
        .iter()
        .filter(|s| s.kind == StreamKind::Audio)
        .collect();
    if all_audio.is_empty() {
        return Vec::new();
    }
    let is_webm = video.container.eq_ignore_ascii_case("webm");
    let mut compat: Vec<&MediaStream> = all_audio
        .iter()
        .copied()
        .filter(|a| {
            if is_webm {
                is_opus_audio(a)
            } else {
                is_aac_audio(a)
            }
        })
        .collect();
    compat.sort_by_key(|a| Reverse(audio_sort_key(a, audio_lang)));
    if compat.is_empty() {
        let mut fallback = all_audio;
        fallback.sort_by_key(|a| Reverse(audio_sort_key(a, audio_lang)));
        return fallback;
    }
    compat
}

/// Builds an ordered list of [`DownloadCandidate`]s for HTTP 403 fallback recovery.
/// The primary candidate (`[0]`) matches `select_stream_pair_with_lang` / `select_stream_with_lang`.
/// Explicit `itag-XXX` selectors (without `|fallback`) return a strict single candidate.
pub fn select_download_candidates<'a>(
    streams: &'a [MediaStream],
    spec: &str,
    audio_lang: Option<&str>,
) -> RuviResult<Vec<DownloadCandidate<'a>>> {
    if streams.is_empty() {
        return Err(RuviError::Unsupported(
            "no downloadable streams found in media source".to_string(),
        ));
    }

    let (trimmed, container_pref) = resolve_composite_spec(streams, spec);
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    // Explicit stream ID: keep strict single candidate for deterministic behavior
    if let Some(exact) = streams.iter().find(|s| s.id.eq_ignore_ascii_case(trimmed)) {
        if exact.kind == StreamKind::Video
            && let Some(audio) = find_best_audio_with_lang(streams, exact, audio_lang)
        {
            return Ok(vec![DownloadCandidate::Dual {
                video: exact,
                audio,
            }]);
        }
        return Ok(vec![DownloadCandidate::Single(exact)]);
    }

    let is_audio_spec = trimmed.eq_ignore_ascii_case("bestaudio")
        || trimmed.eq_ignore_ascii_case("audio")
        || trimmed.eq_ignore_ascii_case("m4a")
        || trimmed.eq_ignore_ascii_case("bestaudio[m4a]")
        || trimmed.eq_ignore_ascii_case("opus")
        || trimmed.eq_ignore_ascii_case("webm-audio");

    if is_audio_spec {
        let mut aac_audios: Vec<&MediaStream> = streams
            .iter()
            .filter(|s| s.kind == StreamKind::Audio && is_aac_audio(s))
            .collect();
        aac_audios.sort_by_key(|s| Reverse(audio_sort_key(s, audio_lang)));

        let mut opus_audios: Vec<&MediaStream> = streams
            .iter()
            .filter(|s| s.kind == StreamKind::Audio && is_opus_audio(s))
            .collect();
        opus_audios.sort_by_key(|s| Reverse(audio_sort_key(s, audio_lang)));

        let mut other_audios: Vec<&MediaStream> = streams
            .iter()
            .filter(|s| s.kind == StreamKind::Audio && !is_aac_audio(s) && !is_opus_audio(s))
            .collect();
        other_audios.sort_by_key(|s| Reverse(audio_sort_key(s, audio_lang)));

        let mut muxed_streams: Vec<&MediaStream> = streams
            .iter()
            .filter(|s| {
                s.kind == StreamKind::VideoAudio && !matches!(s.payload, StreamPayload::Hls { .. })
            })
            .collect();
        // Prefer MP4 (itag-18) and smallest resolution/bandwidth first for fast audio extraction
        muxed_streams.sort_by_key(|s| {
            (
                Reverse(u32::from(s.container.eq_ignore_ascii_case("mp4"))),
                s.height.unwrap_or(u32::MAX),
                s.bandwidth_bps.unwrap_or(u64::MAX),
            )
        });

        let hls_streams: Vec<&MediaStream> = streams
            .iter()
            .filter(|s| matches!(s.payload, StreamPayload::Hls { .. }))
            .collect();

        let want_opus =
            trimmed.eq_ignore_ascii_case("opus") || trimmed.eq_ignore_ascii_case("webm-audio");
        let want_m4a =
            trimmed.eq_ignore_ascii_case("m4a") || trimmed.eq_ignore_ascii_case("bestaudio[m4a]");

        if want_opus {
            for s in opus_audios
                .into_iter()
                .chain(aac_audios)
                .chain(other_audios)
                .chain(muxed_streams)
                .chain(hls_streams)
            {
                push_unique_candidate(&mut out, &mut seen, DownloadCandidate::Single(s));
            }
        } else if want_m4a {
            for s in aac_audios
                .into_iter()
                .chain(muxed_streams)
                .chain(opus_audios)
                .chain(other_audios)
                .chain(hls_streams)
            {
                push_unique_candidate(&mut out, &mut seen, DownloadCandidate::Single(s));
            }
        } else {
            // bestaudio / audio: 140 -> 139 -> 251/250/249 -> other audio -> muxed itag-18 -> yt-hls
            for s in aac_audios
                .into_iter()
                .chain(opus_audios)
                .chain(other_audios)
                .chain(muxed_streams)
                .chain(hls_streams)
            {
                push_unique_candidate(&mut out, &mut seen, DownloadCandidate::Single(s));
            }
        }

        if out.is_empty() {
            return Err(RuviError::Unsupported(
                "no audio stream available".to_string(),
            ));
        }
        return Ok(out);
    }

    let pair_opt = select_stream_pair_with_lang(streams, spec, audio_lang);

    if trimmed.eq_ignore_ascii_case("worst") {
        let primary_single = select_stream_with_lang(streams, spec, audio_lang)?;
        push_unique_candidate(
            &mut out,
            &mut seen,
            DownloadCandidate::Single(primary_single),
        );
        let mut rest: Vec<&MediaStream> = streams
            .iter()
            .filter(|s| !matches!(s.payload, StreamPayload::Hls { .. }))
            .collect();
        rest.sort_by_key(|s| {
            (
                s.height.unwrap_or(u32::MAX),
                s.bandwidth_bps.unwrap_or(u64::MAX),
            )
        });
        for s in rest {
            push_unique_candidate(&mut out, &mut seen, DownloadCandidate::Single(s));
        }
        for s in streams
            .iter()
            .filter(|s| matches!(s.payload, StreamPayload::Hls { .. }))
        {
            push_unique_candidate(&mut out, &mut seen, DownloadCandidate::Single(s));
        }
        return Ok(out);
    }

    if let Some((v, a)) = pair_opt {
        push_unique_candidate(
            &mut out,
            &mut seen,
            DownloadCandidate::Dual { video: v, audio: a },
        );
        for alt_a in compatible_audios_for_video(streams, v, audio_lang) {
            push_unique_candidate(
                &mut out,
                &mut seen,
                DownloadCandidate::Dual {
                    video: v,
                    audio: alt_a,
                },
            );
        }
    } else {
        let primary_single = select_stream_with_lang(streams, spec, audio_lang)?;
        push_unique_candidate(
            &mut out,
            &mut seen,
            DownloadCandidate::Single(primary_single),
        );
    }

    let clean = trimmed.to_ascii_lowercase();
    let prefer_60 = clean.contains("60");
    let prefer_h264 = clean == "h264" || clean == "mp4-h264";
    let target_height = if clean.starts_with("4k") || clean.starts_with("uhd") {
        Some(2160)
    } else if clean.starts_with("8k") {
        Some(4320)
    } else {
        let digits: String = clean.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<u32>().ok()
    };

    let mut adaptive_videos: Vec<&MediaStream> = streams
        .iter()
        .filter(|s| s.kind == StreamKind::Video)
        .collect();
    adaptive_videos.sort_by_key(|s| {
        let h = s.height.unwrap_or(0);
        let within_target = target_height.is_none_or(|th| h <= th);
        let is_avc = s.codecs.as_deref().is_some_and(|c| {
            let l = c.to_ascii_lowercase();
            l.contains("avc") || l.contains("h264")
        });
        let codec_pref = if prefer_h264 { u32::from(is_avc) } else { 1 };
        let is_mp4 = u32::from(s.container.eq_ignore_ascii_case("mp4"));
        let cont_pref = container_pref
            .map(|cp| u32::from(s.container.eq_ignore_ascii_case(cp)))
            .unwrap_or(is_mp4);
        let fps = s
            .frame_rate
            .as_deref()
            .and_then(|f| f.parse::<u32>().ok())
            .unwrap_or(30);
        let fps_pref = if prefer_60 { u32::from(fps >= 60) } else { 1 };
        Reverse((
            u32::from(within_target),
            codec_pref,
            h,
            fps_pref,
            cont_pref,
            s.bandwidth_bps.unwrap_or(0),
        ))
    });

    for v in adaptive_videos {
        let audios = compatible_audios_for_video(streams, v, audio_lang);
        if audios.is_empty() {
            push_unique_candidate(&mut out, &mut seen, DownloadCandidate::Single(v));
        } else {
            for a in audios {
                push_unique_candidate(
                    &mut out,
                    &mut seen,
                    DownloadCandidate::Dual { video: v, audio: a },
                );
            }
        }
    }

    let mut muxed: Vec<&MediaStream> = streams
        .iter()
        .filter(|s| {
            s.kind == StreamKind::VideoAudio && !matches!(s.payload, StreamPayload::Hls { .. })
        })
        .collect();
    muxed.sort_by_key(|s| {
        let h = s.height.unwrap_or(0);
        let within_target = target_height.is_none_or(|th| h <= th);
        let is_mp4 = u32::from(s.container.eq_ignore_ascii_case("mp4"));
        Reverse((
            u32::from(within_target),
            h,
            is_mp4,
            s.bandwidth_bps.unwrap_or(0),
        ))
    });
    for m in muxed {
        push_unique_candidate(&mut out, &mut seen, DownloadCandidate::Single(m));
    }

    for hls in streams
        .iter()
        .filter(|s| matches!(s.payload, StreamPayload::Hls { .. }))
    {
        push_unique_candidate(&mut out, &mut seen, DownloadCandidate::Single(hls));
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::stream::StreamPayload;

    fn mk_stream(
        id: &str,
        kind: StreamKind,
        container: &str,
        height: Option<u32>,
        fps: Option<&str>,
        bw: u64,
        codecs: Option<&str>,
    ) -> MediaStream {
        MediaStream {
            id: id.to_string(),
            kind,
            container: container.to_string(),
            width: height.map(|h| h * 16 / 9),
            height,
            bandwidth_bps: Some(bw),
            codecs: codecs.map(ToString::to_string),
            frame_rate: fps.map(ToString::to_string),
            language: None,
            init_byte_range: None,
            payload: StreamPayload::DirectHttp {
                url: "https://example.com/test".to_string(),
                total_bytes: Some(1024),
                accept_ranges: true,
                etag: None,
                last_modified: None,
            },
        }
    }

    #[test]
    fn test_select_m4a_opus_2160p_and_1080p60() {
        let streams = vec![
            mk_stream(
                "itag-18",
                StreamKind::VideoAudio,
                "mp4",
                Some(360),
                Some("30"),
                400_000,
                Some("avc1"),
            ),
            mk_stream(
                "itag-137",
                StreamKind::Video,
                "mp4",
                Some(1080),
                Some("30"),
                3_000_000,
                Some("avc1"),
            ),
            mk_stream(
                "itag-299",
                StreamKind::Video,
                "mp4",
                Some(1080),
                Some("60"),
                5_000_000,
                Some("avc1"),
            ),
            mk_stream(
                "itag-313",
                StreamKind::Video,
                "webm",
                Some(2160),
                Some("24"),
                20_000_000,
                Some("vp09"),
            ),
            mk_stream(
                "itag-140",
                StreamKind::Audio,
                "m4a",
                None,
                None,
                128_000,
                Some("mp4a.40.2"),
            ),
            mk_stream(
                "itag-251",
                StreamKind::Audio,
                "webm",
                None,
                None,
                160_000,
                Some("opus"),
            ),
        ];

        assert_eq!(select_stream(&streams, "m4a").unwrap().id, "itag-140");
        assert_eq!(select_stream(&streams, "opus").unwrap().id, "itag-251");
        let (v60, a60) = select_stream_pair(&streams, "1080p60").unwrap();
        assert_eq!(v60.id, "itag-299");
        assert_eq!(a60.id, "itag-140");
        let (v4k, a4k) = select_stream_pair(&streams, "2160p").unwrap();
        assert_eq!(v4k.id, "itag-313");
        assert_eq!(a4k.id, "itag-251");

        // Composite fallback specs
        let (vc, _) = select_stream_pair(&streams, "itag-999|1080p60:mp4").unwrap();
        assert_eq!(vc.id, "itag-299");
        let (vw, aw) = select_stream_pair(&streams, "itag-998|2160p:webm").unwrap();
        assert_eq!(vw.id, "itag-313");
        assert_eq!(aw.id, "itag-251");
        let (vp, _) = select_stream_pair(&streams, "itag-137|2160p:webm").unwrap();
        assert_eq!(vp.id, "itag-137");
    }

    #[test]
    fn test_select_download_candidates_ladders_and_explicit_itag() {
        let mut hls = mk_stream(
            "yt-hls",
            StreamKind::VideoAudio,
            "ts",
            None,
            None,
            1_000_000,
            None,
        );
        hls.payload = StreamPayload::Hls {
            playlist_url: "https://example.com/master.m3u8".to_string(),
            init_segment_url: None,
            segments: Vec::new(),
            is_vod: true,
        };
        let streams = vec![
            mk_stream(
                "itag-18",
                StreamKind::VideoAudio,
                "mp4",
                Some(360),
                Some("30"),
                400_000,
                Some("avc1"),
            ),
            mk_stream(
                "itag-22",
                StreamKind::VideoAudio,
                "mp4",
                Some(720),
                Some("30"),
                1_200_000,
                Some("avc1"),
            ),
            mk_stream(
                "itag-137",
                StreamKind::Video,
                "mp4",
                Some(1080),
                Some("30"),
                3_000_000,
                Some("avc1"),
            ),
            mk_stream(
                "itag-299",
                StreamKind::Video,
                "mp4",
                Some(1080),
                Some("60"),
                5_000_000,
                Some("avc1"),
            ),
            mk_stream(
                "itag-140",
                StreamKind::Audio,
                "m4a",
                None,
                None,
                128_000,
                Some("mp4a.40.2"),
            ),
            mk_stream(
                "itag-139",
                StreamKind::Audio,
                "m4a",
                None,
                None,
                48_000,
                Some("mp4a.40.5"),
            ),
            mk_stream(
                "itag-251",
                StreamKind::Audio,
                "webm",
                None,
                None,
                160_000,
                Some("opus"),
            ),
            hls,
        ];

        // bestaudio: 140 -> 139 -> 251 -> itag-18 -> itag-22 -> yt-hls
        let audio_cands = select_download_candidates(&streams, "bestaudio", None).unwrap();
        let audio_ids: Vec<&str> = audio_cands
            .iter()
            .map(|c| match c {
                DownloadCandidate::Single(s) => s.id.as_str(),
                DownloadCandidate::Dual { video, .. } => video.id.as_str(),
            })
            .collect();
        assert_eq!(
            audio_ids,
            vec![
                "itag-140", "itag-139", "itag-251", "itag-18", "itag-22", "yt-hls"
            ]
        );

        // m4a: 140 -> 139 -> itag-18 -> itag-22 -> 251 -> yt-hls
        let m4a_cands = select_download_candidates(&streams, "m4a", None).unwrap();
        let m4a_ids: Vec<&str> = m4a_cands
            .iter()
            .map(|c| match c {
                DownloadCandidate::Single(s) => s.id.as_str(),
                DownloadCandidate::Dual { video, .. } => video.id.as_str(),
            })
            .collect();
        assert_eq!(
            m4a_ids,
            vec![
                "itag-140", "itag-139", "itag-18", "itag-22", "itag-251", "yt-hls"
            ]
        );

        // 1080p60: starts with (299, 140), falls through (299, 139), (137, 140), (137, 139), 22, 18, yt-hls
        let vid_cands = select_download_candidates(&streams, "1080p60", None).unwrap();
        let vid_labels: Vec<String> = vid_cands
            .iter()
            .map(|c| match c {
                DownloadCandidate::Single(s) => s.id.clone(),
                DownloadCandidate::Dual { video, audio } => format!("{}+{}", video.id, audio.id),
            })
            .collect();
        assert_eq!(
            vid_labels,
            vec![
                "itag-299+itag-140",
                "itag-299+itag-139",
                "itag-137+itag-140",
                "itag-137+itag-139",
                "itag-22",
                "itag-18",
                "yt-hls"
            ]
        );

        // Explicit itag-140 stays strict single candidate
        let exact = select_download_candidates(&streams, "itag-140", None).unwrap();
        assert_eq!(exact.len(), 1);
    }
}
