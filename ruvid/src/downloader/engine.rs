use std::path::{Path, PathBuf};

pub use tokio_util::sync::CancellationToken;

use crate::assembly::{write_dual_stream_handoff_manifest, write_handoff_manifest};
use crate::config::RuvidConfig;
use crate::domain::download_job::{
    DownloadJob, DownloadOutcome, DownloadPlan, SimulateReport, SubtitleDownload,
};
use crate::domain::media_manifest::redact_sensitive_url;
use crate::domain::media_source::{Chapter, SubtitleTrack};
use crate::domain::selection::{
    DownloadCandidate, select_download_candidates, select_stream_pair_with_lang,
    select_stream_with_lang,
};
use crate::domain::stream::{MediaStream, StreamPayload};
use crate::downloader::cancellation::spawn_ctrl_c_listener;
use crate::downloader::http_range::{DirectDownloadStats, download_direct_http};
use crate::downloader::segment_worker::download_segmented_stream;
use crate::downloader::throttle::{RateLimiter, parse_rate_limit};
use crate::error::{RuviError, RuviResult};
use crate::resolver::ResolveContext;
use crate::resolver::platform::youtube::{
    INNERTUBE_PROFILE_COUNT, convert_subtitle_payload, parse_timestamp_seconds,
};
use crate::resolver::registry::ResolverRegistry;
use crate::storage::{
    checkpoint_path_for, ensure_writable_destination, part_file_path, resolve_output_path,
    sanitize_filename, segment_temp_dir,
};
use crate::telemetry::{
    DownloadProgress, DualStreamProgress, ProgressCallback, StageCallback, StageEvent,
    wrap_monotonic_progress,
};

pub async fn simulate_download(
    config: &RuvidConfig,
    job: &DownloadJob,
) -> RuviResult<SimulateReport> {
    if job.write_manifest.as_deref() == Some(Path::new("-")) {
        let msg = if job.to_stdout {
            "--stdout cannot be combined with --write-manifest -"
        } else {
            "writing JSON handoff manifest to stdout ('-') is unsupported; specify a file path"
        };
        return Err(RuviError::InvalidArgument(msg.to_string()));
    }

    let rate_spec = job
        .limit_rate
        .as_deref()
        .unwrap_or(&config.network.limit_rate);
    let _ = parse_rate_limit(rate_spec)?;

    let ctx = ResolveContext::build(
        &config.network.user_agent,
        config.network.connect_timeout_seconds,
        job.timeout_seconds,
        job.proxy.as_deref().or(config.network.proxy.as_deref()),
        &job.headers,
        job.allow_private_net || config.network.allow_private_network,
        job.retry_count,
    )?;

    let source = ResolverRegistry::resolve(&ctx, &job.url).await?;

    let dual_stream_pair = if !job.to_stdout
        && (job.audio_lang.is_none() || job.format_spec != "best")
    {
        select_stream_pair_with_lang(&source.streams, &job.format_spec, job.audio_lang.as_deref())
    } else {
        None
    };

    if let Some((video_stream, audio_stream)) = dual_stream_pair {
        let ext = if video_stream.container.is_empty() {
            source.default_ext.as_str()
        } else {
            video_stream.container.as_str()
        };
        let output_path = resolve_output_path(
            job.output_template.as_deref(),
            &config.download.output_dir,
            &source.title,
            ext,
            &video_stream.id,
        )?;
        let v_bytes = match &video_stream.payload {
            StreamPayload::DirectHttp { total_bytes, .. } => *total_bytes,
            _ => None,
        };
        let a_bytes = match &audio_stream.payload {
            StreamPayload::DirectHttp { total_bytes, .. } => *total_bytes,
            _ => None,
        };
        let expected_bytes = match (v_bytes, a_bytes) {
            (Some(v), Some(a)) => Some(v + a),
            (v, a) => v.or(a),
        };
        return Ok(SimulateReport {
            ok: true,
            simulated: true,
            url: redact_sensitive_url(&job.url),
            title: source.title,
            stream_id: format!("{}+{}", video_stream.id, audio_stream.id),
            dual_stream: true,
            container: ext.to_string(),
            output_path: output_path.to_string_lossy().into_owned(),
            expected_bytes,
            width: video_stream.width,
            height: video_stream.height,
        });
    }

    let selected =
        select_stream_with_lang(&source.streams, &job.format_spec, job.audio_lang.as_deref())?;
    let ext = if selected.container.is_empty() {
        source.default_ext.as_str()
    } else {
        selected.container.as_str()
    };
    let output_path = if job.to_stdout {
        PathBuf::from("-")
    } else {
        resolve_output_path(
            job.output_template.as_deref(),
            &config.download.output_dir,
            &source.title,
            ext,
            &selected.id,
        )?
    };
    if job.to_stdout && !matches!(selected.payload, StreamPayload::DirectHttp { .. }) {
        return Err(RuviError::Unsupported(
            "--stdout streaming is only supported for direct HTTP single-stream downloads"
                .to_string(),
        ));
    }
    let expected_bytes = match &selected.payload {
        StreamPayload::DirectHttp { total_bytes, .. } => *total_bytes,
        _ => None,
    };

    Ok(SimulateReport {
        ok: true,
        simulated: true,
        url: redact_sensitive_url(&job.url),
        title: source.title,
        stream_id: selected.id.clone(),
        dual_stream: false,
        container: ext.to_string(),
        output_path: output_path.to_string_lossy().into_owned(),
        expected_bytes,
        width: selected.width,
        height: selected.height,
    })
}

fn emit_stage(
    on_stage: &Option<StageCallback>,
    stage: &str,
    detail: impl AsRef<str>,
    percent_hint: Option<u8>,
) {
    if let Some(cb) = on_stage {
        cb(StageEvent::new(stage, detail, percent_hint));
    }
}

pub async fn execute_download(
    config: &RuvidConfig,
    job: DownloadJob,
    show_progress: bool,
) -> RuviResult<DownloadOutcome> {
    execute_download_with_observers(config, job, show_progress, None, None).await
}

pub async fn execute_download_with_progress(
    config: &RuvidConfig,
    job: DownloadJob,
    show_progress: bool,
    on_progress: Option<ProgressCallback>,
) -> RuviResult<DownloadOutcome> {
    execute_download_with_observers(config, job, show_progress, on_progress, None).await
}

fn check_cancelled(cancel: Option<&CancellationToken>, phase: &str) -> RuviResult<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(RuviError::Cancelled(format!(
            "download cancelled ({phase})"
        )));
    }
    Ok(())
}

pub async fn execute_download_with_observers(
    config: &RuvidConfig,
    job: DownloadJob,
    show_progress: bool,
    on_progress: Option<ProgressCallback>,
    on_stage: Option<StageCallback>,
) -> RuviResult<DownloadOutcome> {
    execute_download_with_control(config, job, show_progress, on_progress, on_stage, None).await
}

pub async fn execute_download_with_control(
    config: &RuvidConfig,
    job: DownloadJob,
    show_progress: bool,
    on_progress: Option<ProgressCallback>,
    on_stage: Option<StageCallback>,
    external_cancel: Option<CancellationToken>,
) -> RuviResult<DownloadOutcome> {
    check_cancelled(external_cancel.as_ref(), "before start")?;
    let guarded_progress = on_progress.map(wrap_monotonic_progress);
    let allow_priv = job.allow_private_net
        || config.network.allow_private_network
        || std::env::var("RUVID_ALLOW_PRIVATE_NET").as_deref() == Ok("1");
    let is_yt = url::Url::parse(&job.url).ok().is_some_and(|u| {
        crate::resolver::platform::youtube::is_youtube_url(&u)
            || (allow_priv && u.query_pairs().any(|(k, v)| k == "v" && !v.is_empty()))
    });

    let is_loopback_url = url::Url::parse(&job.url).ok().is_some_and(|u| {
        u.host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1")
    });

    if !is_loopback_url
        && std::env::var_os("RUVID_SOURCE_ADDRESS").is_none()
        && let Some(cached) = crate::storage::route_cache::lookup_route(&job.url)
        && let Some(ref ip_str) = cached.local_wan_ip
        && let Ok(ip) = ip_str.parse::<std::net::Ipv4Addr>()
        && crate::resolver::local_wan_ipv4_candidates().contains(&ip)
    {
        crate::resolver::set_preferred_local_ipv4(Some(ip));
        emit_stage(
            &on_stage,
            "route_cache",
            format!("Veritabanından kayıtlı WAN arayüzü kullanılıyor: {ip}"),
            None,
        );
    }

    let record_working_route = |url: &str| {
        if is_loopback_url {
            return;
        }
        let client_name = if is_yt {
            crate::resolver::platform::youtube::last_selected_innertube_client()
        } else {
            None
        };
        let wan_ip = crate::resolver::get_preferred_local_ipv4().map(|ip| ip.to_string());
        crate::storage::route_cache::record_success(url, client_name, wan_ip.as_deref());
    };

    emit_stage(
        &on_stage,
        "resolve",
        format!("Resolving {}", redact_sensitive_url(&job.url)),
        Some(10),
    );

    let mut last_err = match execute_download_inner(
        config,
        job.clone(),
        show_progress,
        guarded_progress.clone(),
        on_stage.clone(),
        0,
        external_cancel.clone(),
    )
    .await
    {
        Ok(outcome) => {
            record_working_route(&job.url);
            emit_stage(
                &on_stage,
                "done",
                format!(
                    "Download complete: {} ({} bytes)",
                    outcome.stream_id, outcome.bytes_downloaded
                ),
                Some(80),
            );
            return Ok(outcome);
        }
        Err(RuviError::Network(ref msg)) if is_yt && msg.contains("403") => {
            emit_stage(&on_stage, "http_status", msg.clone(), None);
            RuviError::Network(msg.clone())
        }
        Err(err) => {
            emit_stage(&on_stage, "error", err.to_string(), None);
            return Err(err);
        }
    };

    // If the default WAN interface is throttled or IP-blocked by YouTube's edge node (HTTP 403),
    // automatically fail over across available local WAN interfaces on multi-homed systems first
    // so the fastest ANDROID_VR profile can complete immediately on a clean WAN route.
    if is_yt && !is_loopback_url && std::env::var_os("RUVID_SOURCE_ADDRESS").is_none() {
        let prev_preferred = crate::resolver::get_preferred_local_ipv4();
        for cand_ip in crate::resolver::local_wan_ipv4_candidates() {
            if let Err(err) = check_cancelled(external_cancel.as_ref(), "wan failover") {
                crate::resolver::set_preferred_local_ipv4(prev_preferred);
                emit_stage(&on_stage, "error", err.to_string(), None);
                return Err(err);
            }
            if Some(cand_ip) == prev_preferred {
                continue;
            }
            crate::resolver::set_preferred_local_ipv4(Some(cand_ip));
            emit_stage(
                &on_stage,
                "fallback",
                format!("Failing over to local WAN interface {cand_ip}"),
                None,
            );
            let mut wan_job = job.clone();
            wan_job.resume = false;
            match execute_download_inner(
                config,
                wan_job,
                show_progress,
                guarded_progress.clone(),
                on_stage.clone(),
                0,
                external_cancel.clone(),
            )
            .await
            {
                Ok(outcome) => {
                    record_working_route(&job.url);
                    emit_stage(
                        &on_stage,
                        "done",
                        format!(
                            "Download complete: {} ({} bytes)",
                            outcome.stream_id, outcome.bytes_downloaded
                        ),
                        Some(80),
                    );
                    return Ok(outcome);
                }
                Err(err @ RuviError::Cancelled(_)) => {
                    crate::resolver::set_preferred_local_ipv4(prev_preferred);
                    emit_stage(&on_stage, "error", err.to_string(), None);
                    return Err(err);
                }
                Err(RuviError::Network(ref msg)) if msg.contains("403") => {
                    emit_stage(&on_stage, "http_status", msg.clone(), None);
                    last_err = RuviError::Network(msg.clone());
                }
                Err(RuviError::Unsupported(_)) => {}
                Err(_) => {}
            }
        }
        crate::resolver::set_preferred_local_ipv4(prev_preferred);
    }

    if should_stop_innertube_rotation(&last_err) {
        emit_stage(&on_stage, "error", last_err.to_string(), None);
        return Err(last_err);
    }

    for skip in 1..INNERTUBE_PROFILE_COUNT {
        if let Err(err) = check_cancelled(external_cancel.as_ref(), "innertube fallback") {
            emit_stage(&on_stage, "error", err.to_string(), None);
            return Err(err);
        }
        emit_stage(
            &on_stage,
            "fallback",
            format!("Switching Innertube client profile (attempt {skip})"),
            None,
        );
        let mut retry_job = job.clone();
        // Reset resume state and step down concurrency before switching Innertube client profiles
        // so fresh signed CDN URLs never collide with stale partial checkpoints or burst limits.
        retry_job.resume = false;
        retry_job.jobs = if skip == 1 {
            (job.jobs / 2).clamp(1, 2)
        } else {
            1
        };
        match execute_download_inner(
            config,
            retry_job,
            show_progress,
            guarded_progress.clone(),
            on_stage.clone(),
            skip,
            external_cancel.clone(),
        )
        .await
        {
            Ok(outcome) => {
                record_working_route(&job.url);
                emit_stage(
                    &on_stage,
                    "done",
                    format!(
                        "Download complete: {} ({} bytes)",
                        outcome.stream_id, outcome.bytes_downloaded
                    ),
                    Some(80),
                );
                return Ok(outcome);
            }
            Err(err @ RuviError::Cancelled(_)) => {
                emit_stage(&on_stage, "error", err.to_string(), None);
                return Err(err);
            }
            Err(RuviError::Network(ref msg)) if msg.contains("403") => {
                emit_stage(&on_stage, "http_status", msg.clone(), None);
                last_err = RuviError::Network(msg.clone());
                if should_stop_innertube_rotation(&last_err) {
                    break;
                }
            }
            Err(RuviError::Unsupported(_)) => {}
            Err(err) => {
                emit_stage(&on_stage, "error", err.to_string(), None);
                return Err(err);
            }
        }
    }

    emit_stage(&on_stage, "error", last_err.to_string(), None);
    Err(last_err)
}

fn should_stop_innertube_rotation(err: &RuviError) -> bool {
    matches!(
        err,
        RuviError::Network(msg)
            if msg.contains("all Innertube client profiles exhausted")
                || msg.contains("all Innertube stream probes forbidden")
    )
}

fn cleanup_single_artifacts(output_path: &Path) {
    if output_path == Path::new("-") {
        return;
    }
    let part = part_file_path(output_path);
    let ckpt = checkpoint_path_for(&part);
    let seg_dir = segment_temp_dir(output_path);
    let _ = std::fs::remove_file(&part);
    let _ = std::fs::remove_file(&ckpt);
    let _ = std::fs::remove_dir_all(&seg_dir);
}

#[allow(clippy::too_many_lines)]
async fn execute_download_inner(
    config: &RuvidConfig,
    job: DownloadJob,
    show_progress: bool,
    on_progress: Option<ProgressCallback>,
    on_stage: Option<StageCallback>,
    skip_yt_profiles: usize,
    external_cancel: Option<CancellationToken>,
) -> RuviResult<DownloadOutcome> {
    check_cancelled(external_cancel.as_ref(), "resolve")?;
    if job.write_manifest.as_deref() == Some(Path::new("-")) {
        let msg = if job.to_stdout {
            "--stdout cannot be combined with --write-manifest -"
        } else {
            "writing JSON handoff manifest to stdout ('-') is unsupported; specify a file path"
        };
        return Err(RuviError::InvalidArgument(msg.to_string()));
    }

    let rate_spec = job
        .limit_rate
        .as_deref()
        .unwrap_or(&config.network.limit_rate);
    let rate_limit_bps = parse_rate_limit(rate_spec)?;

    let ctx = ResolveContext::build(
        &config.network.user_agent,
        config.network.connect_timeout_seconds,
        job.timeout_seconds,
        job.proxy.as_deref().or(config.network.proxy.as_deref()),
        &job.headers,
        job.allow_private_net || config.network.allow_private_network,
        job.retry_count,
    )?
    .with_stage_observer(on_stage.clone());

    let parsed_job_url = url::Url::parse(&job.url).ok();
    let use_yt_spec_resolver = skip_yt_profiles > 0
        || parsed_job_url.as_ref().is_some_and(|u| {
            crate::resolver::platform::youtube::is_youtube_url(u)
                || (ctx.allow_private_net
                    && u.query_pairs().any(|(k, v)| k == "v" && !v.is_empty()))
        });

    let source = {
        let resolve_fut = async {
            if use_yt_spec_resolver {
                crate::resolver::platform::youtube::resolve_youtube_url_for_spec(
                    &ctx,
                    &job.url,
                    &job.format_spec,
                    job.audio_lang.as_deref(),
                    skip_yt_profiles,
                )
                .await
            } else {
                ResolverRegistry::resolve(&ctx, &job.url).await
            }
        };
        if let Some(ref ext) = external_cancel {
            tokio::select! {
                biased;
                () = ext.cancelled() => {
                    return Err(RuviError::Cancelled("download cancelled during resolution".to_string()));
                }
                res = resolve_fut => res?,
            }
        } else {
            resolve_fut.await?
        }
    };
    check_cancelled(external_cancel.as_ref(), "after resolve")?;

    emit_stage(
        &on_stage,
        "resolve",
        format!(
            "Resolved {} stream(s) for {}",
            source.streams.len(),
            source.title
        ),
        None,
    );

    let ctx = if let Some(ref ua_override) = source.user_agent_override {
        ResolveContext::build(
            ua_override,
            config.network.connect_timeout_seconds,
            job.timeout_seconds,
            job.proxy.as_deref().or(config.network.proxy.as_deref()),
            &job.headers,
            job.allow_private_net || config.network.allow_private_network,
            job.retry_count,
        )?
        .with_stage_observer(on_stage.clone())
    } else {
        ctx
    };

    let candidates: Vec<DownloadCandidate<'_>> = if job.to_stdout {
        let selected =
            select_stream_with_lang(&source.streams, &job.format_spec, job.audio_lang.as_deref())?;
        if !matches!(selected.payload, StreamPayload::DirectHttp { .. }) {
            return Err(RuviError::Unsupported(
                "--stdout streaming is only supported for direct HTTP single-stream downloads"
                    .to_string(),
            ));
        }
        vec![DownloadCandidate::Single(selected)]
    } else if job.audio_lang.is_some() && job.format_spec == "best" {
        let selected =
            select_stream_with_lang(&source.streams, &job.format_spec, job.audio_lang.as_deref())?;
        let mut list = vec![DownloadCandidate::Single(selected)];
        if let Ok(extra) =
            select_download_candidates(&source.streams, "bestaudio", job.audio_lang.as_deref())
        {
            for c in extra {
                if !list.contains(&c) {
                    list.push(c);
                }
            }
        }
        list
    } else {
        select_download_candidates(&source.streams, &job.format_spec, job.audio_lang.as_deref())?
    };

    let is_loopback_inner = url::Url::parse(&job.url).ok().is_some_and(|u| {
        u.host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1")
    });
    let mut consecutive_403 = 0usize;
    let total_candidates = candidates.len();
    for (cand_idx, candidate) in candidates.into_iter().enumerate() {
        check_cancelled(external_cancel.as_ref(), "candidate loop")?;
        let attempt_resume = if cand_idx == 0 { job.resume } else { false };
        let cand_label = match candidate {
            DownloadCandidate::Dual { video, audio } => format!("{}+{}", video.id, audio.id),
            DownloadCandidate::Single(s) => s.id.clone(),
        };

        if cand_idx == 0 {
            emit_stage(
                &on_stage,
                "client_select",
                format!("Selected stream candidate: {cand_label}"),
                None,
            );
        } else {
            emit_stage(
                &on_stage,
                "fallback",
                format!("HTTP 403 fallback to stream candidate: {cand_label}"),
                None,
            );
        }

        emit_stage(
            &on_stage,
            "download",
            format!("Downloading {cand_label}"),
            Some(12),
        );

        let attempt_res: RuviResult<DownloadOutcome> = match candidate {
            DownloadCandidate::Dual {
                video: video_stream,
                audio: audio_stream,
            } => {
                let ext = if video_stream.container.is_empty() {
                    source.default_ext.as_str()
                } else {
                    video_stream.container.as_str()
                };
                let output_path = resolve_output_path(
                    job.output_template.as_deref(),
                    &config.download.output_dir,
                    &source.title,
                    ext,
                    &video_stream.id,
                )?;
                ensure_writable_destination(&output_path, job.overwrite)?;

                let parent = output_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let raw_stem = output_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("media");
                let stem = sanitize_filename(raw_stem);
                let video_output_path = parent.join(format!("{stem}.video.part"));
                let audio_output_path = parent.join(format!("{stem}.audio.part"));

                let v_bytes = match &video_stream.payload {
                    StreamPayload::DirectHttp { total_bytes, .. } => *total_bytes,
                    _ => None,
                };
                let a_bytes = match &audio_stream.payload {
                    StreamPayload::DirectHttp { total_bytes, .. } => *total_bytes,
                    _ => None,
                };

                let video_plan = DownloadPlan {
                    source: source.clone(),
                    stream: video_stream.clone(),
                    output_path: video_output_path.clone(),
                    jobs: job.jobs.max(1),
                    resume: attempt_resume,
                    overwrite: job.overwrite,
                    rate_limit_bps,
                    retry_count: job.retry_count,
                    timeout_seconds: job.timeout_seconds,
                    to_stdout: false,
                };
                let audio_plan = DownloadPlan {
                    source: source.clone(),
                    stream: audio_stream.clone(),
                    output_path: audio_output_path.clone(),
                    jobs: job.jobs.max(1),
                    resume: attempt_resume,
                    overwrite: job.overwrite,
                    rate_limit_bps,
                    retry_count: job.retry_count,
                    timeout_seconds: job.timeout_seconds,
                    to_stdout: false,
                };

                let cancel = if let Some(ref ext) = external_cancel {
                    ext.clone()
                } else {
                    let token = CancellationToken::new();
                    spawn_ctrl_c_listener(token.clone());
                    token
                };
                let limiter = RateLimiter::new(rate_limit_bps);
                let dual_progress = DualStreamProgress::new(
                    show_progress,
                    v_bytes,
                    a_bytes,
                    &source.title,
                    on_progress.clone(),
                );

                let is_svpuc_dual = [&video_stream.payload, &audio_stream.payload].iter().any(|p| {
                    matches!(p, StreamPayload::DirectHttp { url, .. } if url.contains("svpuc=1"))
                });

                let dl_res = if is_svpuc_dual {
                    let v = dispatch_stream_download(
                        &ctx,
                        &video_plan,
                        video_stream,
                        &dual_progress.video_progress,
                        &limiter,
                        &cancel,
                    )
                    .await;
                    match v {
                        Ok(vs) => {
                            let a = dispatch_stream_download(
                                &ctx,
                                &audio_plan,
                                audio_stream,
                                &dual_progress.audio_progress,
                                &limiter,
                                &cancel,
                            )
                            .await;
                            a.map(|as_| (vs, as_))
                        }
                        Err(err) => Err(err),
                    }
                } else if cand_idx + 1 < total_candidates {
                    // Run both branches to completion so a fast sibling 404 never cancels a 403 mid-flight.
                    let (v_res, a_res) = tokio::join!(
                        dispatch_stream_download(
                            &ctx,
                            &video_plan,
                            video_stream,
                            &dual_progress.video_progress,
                            &limiter,
                            &cancel
                        ),
                        dispatch_stream_download(
                            &ctx,
                            &audio_plan,
                            audio_stream,
                            &dual_progress.audio_progress,
                            &limiter,
                            &cancel
                        ),
                    );
                    match (v_res, a_res) {
                        (Ok(vs), Ok(as_)) => Ok((vs, as_)),
                        (Err(err @ RuviError::Cancelled(_)), _)
                        | (_, Err(err @ RuviError::Cancelled(_))) => Err(err),
                        (Err(RuviError::Network(msg)), _) | (_, Err(RuviError::Network(msg)))
                            if msg.contains("403") =>
                        {
                            Err(RuviError::Network(msg))
                        }
                        (Err(err), _) | (_, Err(err)) => Err(err),
                    }
                } else {
                    tokio::try_join!(
                        dispatch_stream_download(
                            &ctx,
                            &video_plan,
                            video_stream,
                            &dual_progress.video_progress,
                            &limiter,
                            &cancel
                        ),
                        dispatch_stream_download(
                            &ctx,
                            &audio_plan,
                            audio_stream,
                            &dual_progress.audio_progress,
                            &limiter,
                            &cancel
                        ),
                    )
                };

                match dl_res {
                    Ok((v_stats, a_stats)) => {
                        if let Err(err) = check_cancelled(external_cancel.as_ref(), "before remux")
                        {
                            cleanup_single_artifacts(&video_output_path);
                            cleanup_single_artifacts(&audio_output_path);
                            let _ = std::fs::remove_file(&video_output_path);
                            let _ = std::fs::remove_file(&audio_output_path);
                            return Err(err);
                        }
                        dual_progress.finish();
                        let total_downloaded = v_stats.bytes_downloaded + a_stats.bytes_downloaded;
                        emit_stage(
                            &on_stage,
                            "remux",
                            format!("Remuxing {}+{}", video_stream.id, audio_stream.id),
                            None,
                        );
                        remux_dual_streams(
                            &video_output_path,
                            &audio_output_path,
                            &output_path,
                            job.write_manifest.is_some(),
                        )
                        .await?;

                        if let Err(err) =
                            check_cancelled(external_cancel.as_ref(), "before post-process")
                        {
                            let _ = std::fs::remove_file(&output_path);
                            return Err(err);
                        }
                        let chapters_out =
                            apply_clip_and_chapters(&job, &output_path, &source.chapters).await?;

                        let downloaded_subtitles = if job.subtitles && !source.subtitles.is_empty()
                        {
                            download_matching_subtitles(
                                &ctx,
                                &source.subtitles,
                                job.subtitles_lang.as_deref(),
                                &job.sub_format,
                                &output_path,
                                job.overwrite,
                            )
                            .await?
                        } else {
                            Vec::new()
                        };

                        let manifest_path_str = if let Some(ref m_path) = job.write_manifest {
                            write_dual_stream_handoff_manifest(
                                m_path,
                                &source,
                                video_stream,
                                audio_stream,
                                &video_output_path,
                                &audio_output_path,
                                &output_path,
                                total_downloaded,
                                &downloaded_subtitles,
                            )?;
                            Some(m_path.to_string_lossy().into_owned())
                        } else {
                            None
                        };

                        Ok(DownloadOutcome {
                            ok: true,
                            url: redact_sensitive_url(&job.url),
                            title: source.title.clone(),
                            stream_id: format!("{}+{}", video_stream.id, audio_stream.id),
                            output_path: output_path.to_string_lossy().into_owned(),
                            bytes_downloaded: total_downloaded,
                            resumed: v_stats.resumed || a_stats.resumed,
                            chunks_total: v_stats.chunks_total + a_stats.chunks_total,
                            chunks_resumed: v_stats.chunks_resumed + a_stats.chunks_resumed,
                            manifest_path: manifest_path_str,
                            subtitles: downloaded_subtitles,
                            chapters: chapters_out,
                        })
                    }
                    Err(err) => {
                        cleanup_single_artifacts(&video_output_path);
                        cleanup_single_artifacts(&audio_output_path);
                        let _ = std::fs::remove_file(&video_output_path);
                        let _ = std::fs::remove_file(&audio_output_path);
                        Err(err)
                    }
                }
            }
            DownloadCandidate::Single(selected_ref) => {
                let selected = selected_ref.clone();
                let output_path = if job.to_stdout {
                    PathBuf::from("-")
                } else {
                    let ext = if selected.container.is_empty() {
                        source.default_ext.as_str()
                    } else {
                        selected.container.as_str()
                    };
                    let resolved = resolve_output_path(
                        job.output_template.as_deref(),
                        &config.download.output_dir,
                        &source.title,
                        ext,
                        &selected.id,
                    )?;
                    ensure_writable_destination(&resolved, job.overwrite)?;
                    resolved
                };

                if job.to_stdout && !matches!(selected.payload, StreamPayload::DirectHttp { .. }) {
                    return Err(RuviError::Unsupported(
                        "--stdout streaming is only supported for direct HTTP single-stream downloads"
                            .to_string(),
                    ));
                }

                let total_bytes = match &selected.payload {
                    StreamPayload::DirectHttp { total_bytes, .. } => *total_bytes,
                    _ => None,
                };

                let plan = DownloadPlan {
                    source: source.clone(),
                    stream: selected.clone(),
                    output_path: output_path.clone(),
                    jobs: job.jobs.max(1),
                    resume: attempt_resume,
                    overwrite: job.overwrite,
                    rate_limit_bps,
                    retry_count: job.retry_count,
                    timeout_seconds: job.timeout_seconds,
                    to_stdout: job.to_stdout,
                };

                let cancel = if let Some(ref ext) = external_cancel {
                    ext.clone()
                } else {
                    let token = CancellationToken::new();
                    spawn_ctrl_c_listener(token.clone());
                    token
                };
                let limiter = RateLimiter::new(plan.rate_limit_bps);
                let progress = DownloadProgress::with_callback(
                    show_progress && !job.to_stdout,
                    total_bytes,
                    &source.title,
                    on_progress.clone(),
                );

                match dispatch_stream_download(&ctx, &plan, &selected, &progress, &limiter, &cancel)
                    .await
                {
                    Ok(stats) => {
                        if let Err(err) =
                            check_cancelled(external_cancel.as_ref(), "before post-process")
                        {
                            if !job.to_stdout {
                                let _ = std::fs::remove_file(&output_path);
                            }
                            return Err(err);
                        }
                        progress.finish();

                        let chapters_out = if !job.to_stdout {
                            apply_clip_and_chapters(&job, &output_path, &source.chapters).await?
                        } else {
                            Vec::new()
                        };

                        let downloaded_subtitles =
                            if job.subtitles && !job.to_stdout && !source.subtitles.is_empty() {
                                download_matching_subtitles(
                                    &ctx,
                                    &source.subtitles,
                                    job.subtitles_lang.as_deref(),
                                    &job.sub_format,
                                    &output_path,
                                    job.overwrite,
                                )
                                .await?
                            } else {
                                Vec::new()
                            };

                        let manifest_path_str = if let Some(ref m_path) = job.write_manifest {
                            write_handoff_manifest(
                                m_path,
                                &source,
                                &selected,
                                &output_path,
                                stats.bytes_downloaded,
                                &downloaded_subtitles,
                            )?;
                            Some(m_path.to_string_lossy().into_owned())
                        } else {
                            None
                        };

                        Ok(DownloadOutcome {
                            ok: true,
                            url: redact_sensitive_url(&job.url),
                            title: source.title.clone(),
                            stream_id: selected.id,
                            output_path: output_path.to_string_lossy().into_owned(),
                            bytes_downloaded: stats.bytes_downloaded,
                            resumed: stats.resumed,
                            chunks_total: stats.chunks_total,
                            chunks_resumed: stats.chunks_resumed,
                            manifest_path: manifest_path_str,
                            subtitles: downloaded_subtitles,
                            chapters: chapters_out,
                        })
                    }
                    Err(err) => {
                        cleanup_single_artifacts(&output_path);
                        Err(err)
                    }
                }
            }
        };

        match attempt_res {
            Ok(outcome) => return Ok(outcome),
            Err(RuviError::Network(ref msg))
                if msg.contains("403") && cand_idx + 1 < total_candidates =>
            {
                emit_stage(&on_stage, "http_status", msg.clone(), None);
                consecutive_403 += 1;
                if !is_loopback_inner && consecutive_403 >= 2 {
                    return Err(RuviError::Network(msg.clone()));
                }
                continue;
            }
            Err(err) => return Err(err),
        }
    }

    Err(RuviError::Unsupported(
        "no downloadable stream candidate succeeded".to_string(),
    ))
}

async fn download_matching_subtitles(
    ctx: &ResolveContext,
    tracks: &[SubtitleTrack],
    lang_filter: Option<&str>,
    target_format: &str,
    media_output: &Path,
    overwrite: bool,
) -> RuviResult<Vec<SubtitleDownload>> {
    let mut results = Vec::new();
    let parent = media_output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let raw_stem = media_output
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("media");
    let stem = sanitize_filename(raw_stem);
    let normalized_fmt = match target_format.trim().to_ascii_lowercase().as_str() {
        "srt" => "srt",
        "sbv" => "sbv",
        _ => "vtt",
    };

    for track in tracks {
        if let Some(wanted) = lang_filter
            && !track.language.eq_ignore_ascii_case(wanted)
        {
            continue;
        }
        let safe_lang = sanitize_filename(&track.language);
        let safe_ext = sanitize_filename(normalized_fmt);
        let sub_path = parent.join(format!("{stem}.{safe_lang}.{safe_ext}"));
        if sub_path.exists() && !overwrite {
            continue;
        }
        let (body, _, _) = ctx.fetch_text_limited(&track.url).await?;
        let converted = convert_subtitle_payload(&body, normalized_fmt);
        std::fs::write(&sub_path, converted.as_bytes())?;
        results.push(SubtitleDownload {
            language: track.language.clone(),
            path: sub_path.to_string_lossy().into_owned(),
            format: normalized_fmt.to_string(),
        });
    }

    Ok(results)
}

async fn dispatch_stream_download(
    ctx: &ResolveContext,
    plan: &DownloadPlan,
    stream: &MediaStream,
    progress: &DownloadProgress,
    limiter: &RateLimiter,
    cancel: &CancellationToken,
) -> RuviResult<DirectDownloadStats> {
    match stream.payload.clone() {
        StreamPayload::DirectHttp {
            url,
            total_bytes,
            accept_ranges,
            etag,
            last_modified,
        } => {
            download_direct_http(
                ctx,
                plan,
                &url,
                total_bytes,
                accept_ranges,
                etag,
                last_modified,
                progress,
                limiter,
                cancel,
            )
            .await
        }
        StreamPayload::Hls {
            playlist_url,
            init_segment_url,
            segments,
            ..
        } => {
            download_segmented_stream(
                ctx,
                plan,
                &playlist_url,
                init_segment_url,
                segments,
                true,
                progress,
                limiter,
                cancel,
            )
            .await
        }
        StreamPayload::Dash {
            mpd_url,
            init_segment_url,
            segments,
        } => {
            download_segmented_stream(
                ctx,
                plan,
                &mpd_url,
                init_segment_url,
                segments,
                false,
                progress,
                limiter,
                cancel,
            )
            .await
        }
    }
}

// Muxing and trimming run in-process through the pure-Rust `ruvic` library:
// no child process, no PATH lookup, no external ffmpeg/ruvic binary.
async fn remux_dual_streams(
    video_part: &Path,
    audio_part: &Path,
    output_path: &Path,
    keep_parts: bool,
) -> RuviResult<()> {
    use ruvic::operations::remux::{RemuxRequest, execute_remux};
    let req = RemuxRequest {
        input: video_part.to_path_buf(),
        secondary_input: Some(audio_part.to_path_buf()),
        output: output_path.to_path_buf(),
        overwrite: true,
        video_stream: None,
        audio_stream: None,
    };
    execute_remux(
        &ruvic::backend::native::NativeMediaBackend::new(),
        &ruvic::config::RuvicConfig::default(),
        req,
        false,
    )
    .await
    // Parts are kept on failure so the downloaded bytes are not lost.
    .map_err(|e| RuviError::General(format!("dual-stream remux failed: {e}")))?;
    if !keep_parts {
        let _ = std::fs::remove_file(video_part);
        let _ = std::fs::remove_file(audio_part);
    }
    Ok(())
}

fn resolve_clip_range(job: &DownloadJob) -> RuviResult<Option<(f64, Option<f64>)>> {
    if let Some(ref clip_spec) = job.clip {
        let (a, b) = clip_spec.split_once('-').ok_or_else(|| {
            RuviError::InvalidArgument(format!(
                "invalid --clip range '{clip_spec}' (expected START-END)"
            ))
        })?;
        let start_s = parse_timestamp_seconds(a).ok_or_else(|| {
            RuviError::InvalidArgument(format!("invalid clip start timestamp '{a}'"))
        })?;
        let end_s = parse_timestamp_seconds(b).ok_or_else(|| {
            RuviError::InvalidArgument(format!("invalid clip end timestamp '{b}'"))
        })?;
        if end_s <= start_s {
            return Err(RuviError::InvalidArgument(
                "clip end timestamp must be greater than start timestamp".to_string(),
            ));
        }
        return Ok(Some((start_s, Some(end_s))));
    }

    let start_opt = match job.start_time.as_deref() {
        Some(s) => Some(
            parse_timestamp_seconds(s)
                .ok_or_else(|| RuviError::InvalidArgument(format!("invalid --start-time '{s}'")))?,
        ),
        None => None,
    };
    let end_opt = match job.end_time.as_deref() {
        Some(e) => Some(
            parse_timestamp_seconds(e)
                .ok_or_else(|| RuviError::InvalidArgument(format!("invalid --end-time '{e}'")))?,
        ),
        None => None,
    };

    if let Some(dur) = job.duration_seconds
        && dur <= 0.0
    {
        return Err(RuviError::InvalidArgument(
            "--duration must be greater than 0".to_string(),
        ));
    }

    if start_opt.is_none() && end_opt.is_none() && job.duration_seconds.is_none() {
        return Ok(None);
    }

    let start_s = start_opt.unwrap_or(0.0);
    let computed_end = if let Some(e) = end_opt {
        if e <= start_s {
            return Err(RuviError::InvalidArgument(
                "--end-time must be greater than --start-time".to_string(),
            ));
        }
        Some(e)
    } else {
        job.duration_seconds.map(|d| start_s + d)
    };

    Ok(Some((start_s, computed_end)))
}

async fn apply_clip_and_chapters(
    job: &DownloadJob,
    output_path: &Path,
    chapters: &[Chapter],
) -> RuviResult<Vec<String>> {
    if !output_path.is_file() {
        return Ok(Vec::new());
    }
    let ext = output_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mp4")
        .to_string();

    if let Some((start_s, end_opt)) = resolve_clip_range(job)? {
        // Keep the real extension so ruvic picks the matching container.
        let tmp_clip = output_path.with_extension(format!("clip.tmp.{ext}"));
        trim_media_range(output_path, &tmp_clip, start_s, end_opt).await?;
        std::fs::rename(&tmp_clip, output_path)?;
    }

    let mut chapter_files = Vec::new();
    if job.split_chapters && !chapters.is_empty() {
        let parent = output_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        for (i, ch) in chapters.iter().enumerate() {
            let clean_title = sanitize_filename(&ch.title);
            let chap_path = parent.join(format!("{:02} - {clean_title}.{ext}", i + 1));
            trim_media_range(
                output_path,
                &chap_path,
                ch.start_seconds,
                Some(ch.end_seconds),
            )
            .await?;
            chapter_files.push(chap_path.to_string_lossy().into_owned());
        }
    }

    Ok(chapter_files)
}

async fn trim_media_range(
    src_path: &Path,
    dst_path: &Path,
    start_s: f64,
    end_opt: Option<f64>,
) -> RuviResult<()> {
    use ruvic::operations::trim::{TrimRequest, execute_trim};
    let req = TrimRequest {
        input: src_path.to_path_buf(),
        output: dst_path.to_path_buf(),
        start: format!("{start_s:.3}"),
        end: None,
        duration: end_opt.map(|e| (e - start_s).max(0.1)),
        reencode: false,
        overwrite: true,
    };
    // A failed trim is an error: the old proportional byte-copy fallback wrote corrupt files.
    execute_trim(
        &ruvic::backend::native::NativeMediaBackend::new(),
        &ruvic::config::RuvicConfig::default(),
        req,
        false,
    )
    .await
    .map(|_| ())
    .map_err(|e| RuviError::General(format!("trim failed: {e}")))
}
