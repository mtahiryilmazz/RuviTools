mod common;

use std::sync::{Arc, Mutex};

use common::synthetic_media::Mp4FixtureBuilder;
use common::{MockHttpServer, RoutePayload};
use ruvid::config::RuvidConfig;
use ruvid::domain::download_job::DownloadJob;
use ruvid::downloader::execute_download_with_observers;
use ruvid::telemetry::{ProgressCallback, StageCallback, StageEvent};

fn sample_job(url: String, out_dir: &std::path::Path, format_spec: &str) -> DownloadJob {
    DownloadJob {
        url,
        output_template: Some(out_dir.join("%(title)s.%(ext)s")),
        format_spec: format_spec.to_string(),
        jobs: 4,
        resume: false,
        overwrite: true,
        limit_rate: None,
        retry_count: 3,
        timeout_seconds: 15,
        proxy: None,
        headers: Vec::new(),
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
        allow_private_net: true,
    }
}

#[tokio::test]
async fn m1_header_hygiene_watch_innertube_and_cdn() {
    let server = MockHttpServer::start().await;
    let audio_bytes = b"CLEAN_M4A_PAYLOAD_123456".to_vec();
    server.set_route(
        "/cdn/audio.m4a",
        RoutePayload::bytes(audio_bytes.clone(), "audio/mp4"),
    );

    let watch_html = r#"<!doctype html>
<html><head><title>Header Hygiene</title></head>
<body>youtube.com watch page</body></html>"#;
    server.set_route("/watch", RoutePayload::text(watch_html, "text/html"));

    let base_c = server.base_url.clone();
    let len_str = audio_bytes.len().to_string();
    server.set_handler("/youtubei/v1/player", move |req| {
        let body_json: serde_json::Value =
            serde_json::from_slice(&req.body).unwrap_or(serde_json::Value::Null);
        let client_name = body_json
            .pointer("/context/client/clientName")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if client_name == "ANDROID_VR" {
            let resp_json = serde_json::json!({
                "playabilityStatus": { "status": "OK" },
                "videoDetails": { "videoId": "HDR1", "title": "Header Hygiene" },
                "streamingData": {
                    "formats": [],
                    "adaptiveFormats": [{
                        "itag": 140,
                        "url": format!("{base_c}/cdn/audio.m4a"),
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "bitrate": 128000,
                        "contentLength": len_str
                    }]
                }
            });
            RoutePayload::text(&resp_json.to_string(), "application/json")
        } else {
            RoutePayload::text(
                r#"{"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Sign in"}}"#,
                "application/json",
            )
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let out_file = tmp.path().join("hdr.m4a");
    common::ruvid_cmd(tmp.path())
        .args([
            "get",
            &format!("{}/watch?v=HDR1", server.base_url),
            "-f",
            "bestaudio",
            "-o",
            out_file.to_str().unwrap(),
            "--json",
        ])
        .assert()
        .success();
    assert_eq!(std::fs::read(&out_file).unwrap(), audio_bytes);

    let recs = server.recorded_requests();
    let watch_req = recs
        .iter()
        .find(|r| r.path_only == "/watch")
        .expect("watch request");
    assert_eq!(
        watch_req.headers.get("sec-fetch-mode").map(String::as_str),
        Some("navigate")
    );
    assert!(
        watch_req
            .headers
            .get("accept")
            .is_some_and(|a| a.contains("text/html"))
    );

    let innertube_reqs: Vec<_> = recs
        .iter()
        .filter(|r| r.path_only == "/youtubei/v1/player")
        .collect();
    assert!(!innertube_reqs.is_empty());
    for req in &innertube_reqs {
        assert_eq!(
            req.headers.get("accept").map(String::as_str),
            Some("*/*"),
            "Innertube should send Accept: */*"
        );
        assert!(
            !req.headers.contains_key("sec-fetch-mode"),
            "Innertube must NOT send sec-fetch-mode: {:?}",
            req.headers
        );
        assert!(req.headers.contains_key("x-youtube-client-name"));
        assert!(req.headers.contains_key("x-youtube-client-version"));
    }

    let cdn_req = recs
        .iter()
        .find(|r| r.path_only == "/cdn/audio.m4a")
        .expect("CDN request");
    assert_eq!(
        cdn_req.headers.get("accept").map(String::as_str),
        Some("*/*")
    );
    assert_eq!(
        cdn_req.headers.get("accept-encoding").map(String::as_str),
        Some("identity")
    );
    assert!(
        !cdn_req.headers.contains_key("sec-fetch-mode"),
        "CDN request must NOT send sec-fetch-mode"
    );
    assert!(
        cdn_req
            .headers
            .get("user-agent")
            .is_some_and(|ua| ua.contains("1.65.10")),
        "expected updated AndroidVr UA 1.65.10, got {:?}",
        cdn_req.headers.get("user-agent")
    );
}

#[tokio::test]
async fn m1_svpuc_audio_uses_single_get_and_signed_403_fails_fast() {
    let server = MockHttpServer::start().await;
    let audio_bytes: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
    server.set_route(
        "/cdn/svpuc_audio.m4a",
        RoutePayload::bytes(audio_bytes.clone(), "audio/mp4"),
    );

    let html = format!(
        r#"<!doctype html><html><head><title>SVPUC Audio</title></head><body><script>
var ytInitialPlayerResponse = {{
  "playabilityStatus": {{ "status": "OK" }},
  "videoDetails": {{ "videoId": "SVPUC1", "title": "SVPUC Audio" }},
  "streamingData": {{
    "formats": [],
    "adaptiveFormats": [{{
      "itag": 140,
      "url": "{}/cdn/svpuc_audio.m4a?svpuc=1&expire=1764140000&sig=S1",
      "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
      "bitrate": 128000,
      "contentLength": "{}"
    }}]
  }}
}};
</script></body></html>"#,
        server.base_url,
        audio_bytes.len()
    );
    server.set_route("/watch_svpuc", RoutePayload::text(&html, "text/html"));

    let tmp = tempfile::tempdir().unwrap();
    let out_file = tmp.path().join("svpuc.m4a");
    let out = common::ruvid_cmd(tmp.path())
        .args([
            "get",
            &format!("{}/watch_svpuc", server.base_url),
            "-f",
            "bestaudio",
            "--jobs",
            "4",
            "-o",
            out_file.to_str().unwrap(),
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let json_val: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json_val["chunks_total"], serde_json::json!(1));
    assert_eq!(std::fs::read(&out_file).unwrap(), audio_bytes);

    let cdn_reqs: Vec<_> = server
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path_only == "/cdn/svpuc_audio.m4a")
        .collect();
    assert_eq!(cdn_reqs.len(), 1, "svpuc=1 audio must use single GET");
    assert!(
        !cdn_reqs[0].headers.contains_key("range"),
        "svpuc=1 audio must not send Range header"
    );

    // Part B: 403 on signed chunked URL must fail fast (1 attempt, not 3x transient retry burn)
    server.clear_requests();
    let mut err_403 = RoutePayload::text("Forbidden", "text/plain");
    err_403.status = 403;
    server.set_route("/cdn/signed_chunked.mp4", err_403);

    let mut cfg = RuvidConfig::default();
    cfg.download.output_dir = tmp.path().to_path_buf();
    let mut job = sample_job(
        format!(
            "{}/cdn/signed_chunked.mp4?expire=1764140000&sig=SECRET_SIG",
            server.base_url
        ),
        tmp.path(),
        "best",
    );
    job.retry_count = 3;
    let res = execute_download_with_observers(&cfg, job, false, None, None).await;
    assert!(res.is_err());

    let signed_reqs: Vec<_> = server
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path_only == "/cdn/signed_chunked.mp4")
        .collect();
    // 1 probe + 1 failed GET (NOT 1 + 4 attempts from transient retry burn)
    assert!(
        signed_reqs.len() <= 2,
        "expected fast-fail without 3x retry burn, got {} requests",
        signed_reqs.len()
    );
}

#[tokio::test]
async fn m1_audio_403_intra_source_fallback_ladder_recovers_via_muxed_itag18() {
    let server = MockHttpServer::start().await;
    let mut forbidden = RoutePayload::text("Forbidden", "text/plain");
    forbidden.status = 403;
    server.set_route("/cdn/itag140.m4a", forbidden.clone());
    server.set_route("/cdn/itag251.webm", forbidden);

    let muxed_bytes = Mp4FixtureBuilder::new()
        .video(640, 360)
        .duration(1.0)
        .build_faststart();
    server.set_route(
        "/cdn/itag18.mp4",
        RoutePayload::bytes(muxed_bytes.clone(), "video/mp4"),
    );

    let html = format!(
        r#"<!doctype html><html><head><title>Audio Ladder</title></head><body><script>
var ytInitialPlayerResponse = {{
  "playabilityStatus": {{ "status": "OK" }},
  "videoDetails": {{ "videoId": "LADDER1", "title": "Audio Ladder" }},
  "streamingData": {{
    "formats": [{{
      "itag": 18,
      "url": "{base}/cdn/itag18.mp4?c=ANDROID",
      "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
      "width": 640,
      "height": 360,
      "bitrate": 500000,
      "contentLength": "{len18}"
    }}],
    "adaptiveFormats": [
      {{
        "itag": 140,
        "url": "{base}/cdn/itag140.m4a?c=ANDROID&expire=1764140000&sig=S140",
        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
        "bitrate": 128000,
        "contentLength": "32768"
      }},
      {{
        "itag": 251,
        "url": "{base}/cdn/itag251.webm?c=ANDROID&expire=1764140000&sig=S251",
        "mimeType": "audio/webm; codecs=\"opus\"",
        "bitrate": 160000,
        "contentLength": "32768"
      }}
    ]
  }}
}};
</script></body></html>"#,
        base = server.base_url,
        len18 = muxed_bytes.len()
    );
    server.set_route("/watch_ladder", RoutePayload::text(&html, "text/html"));

    let tmp = tempfile::tempdir().unwrap();
    let out_file = tmp.path().join("ladder.mp4");
    let out = common::ruvid_cmd(tmp.path())
        .args([
            "get",
            &format!("{}/watch_ladder", server.base_url),
            "-f",
            "bestaudio",
            "-o",
            out_file.to_str().unwrap(),
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let json_val: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json_val["stream_id"], serde_json::json!("itag-18"));
    assert_eq!(std::fs::read(&out_file).unwrap(), muxed_bytes);
}

#[tokio::test]
async fn m1_innertube_client_fallback_and_no_modulo_wrap_on_all_403() {
    let server = MockHttpServer::start().await;
    let mut forbidden = RoutePayload::text("Forbidden", "text/plain");
    forbidden.status = 403;
    let ios_bytes = b"IOS_RECOVERED_ITAG_140_BYTES".to_vec();

    server.set_route("/cdn/android_140.m4a", forbidden.clone());
    server.set_route(
        "/cdn/ios_140.m4a",
        RoutePayload::bytes(ios_bytes.clone(), "audio/mp4"),
    );
    server.set_route(
        "/watch",
        RoutePayload::text("<html><body>youtube.com</body></html>", "text/html"),
    );

    let base_c = server.base_url.clone();
    let ios_len = ios_bytes.len().to_string();
    server.set_handler("/youtubei/v1/player", move |req| {
        let body: serde_json::Value =
            serde_json::from_slice(&req.body).unwrap_or(serde_json::Value::Null);
        let client_name = body
            .pointer("/context/client/clientName")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        match client_name {
            "ANDROID" => RoutePayload::text(
                &serde_json::json!({
                    "playabilityStatus": { "status": "OK" },
                    "videoDetails": { "videoId": "CLI403", "title": "Client Fallback" },
                    "streamingData": {
                        "formats": [],
                        "adaptiveFormats": [{
                            "itag": 140,
                            "url": format!("{base_c}/cdn/android_140.m4a?c=ANDROID"),
                            "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                            "bitrate": 128000,
                            "contentLength": "32768"
                        }]
                    }
                })
                .to_string(),
                "application/json",
            ),
            "IOS" => RoutePayload::text(
                &serde_json::json!({
                    "playabilityStatus": { "status": "OK" },
                    "videoDetails": { "videoId": "CLI403", "title": "Client Fallback" },
                    "streamingData": {
                        "formats": [],
                        "adaptiveFormats": [{
                            "itag": 140,
                            "url": format!("{base_c}/cdn/ios_140.m4a?c=IOS"),
                            "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                            "bitrate": 128000,
                            "contentLength": ios_len
                        }]
                    }
                })
                .to_string(),
                "application/json",
            ),
            _ => RoutePayload::text(
                r#"{"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Sign in"}}"#,
                "application/json",
            ),
        }
    });

    // Subcase A: IOS is tried first or after ANDROID and recovers cleanly
    let tmp = tempfile::tempdir().unwrap();
    let out_file = tmp.path().join("cli_recover.m4a");
    common::ruvid_cmd(tmp.path())
        .args([
            "get",
            &format!("{}/watch?v=CLI403", server.base_url),
            "-f",
            "bestaudio",
            "-o",
            out_file.to_str().unwrap(),
            "--json",
        ])
        .assert()
        .success();
    assert_eq!(std::fs::read(&out_file).unwrap(), ios_bytes);

    // Subcase B: Both IOS and ANDROID return 403 -> verify no modulo wrap-around!
    server.clear_requests();
    server.set_route("/cdn/ios_140.m4a", forbidden);

    let out_fail = tmp.path().join("cli_fail.m4a");
    common::ruvid_cmd(tmp.path())
        .args([
            "get",
            &format!("{}/watch?v=CLI403", server.base_url),
            "-f",
            "bestaudio",
            "-o",
            out_fail.to_str().unwrap(),
        ])
        .assert()
        .failure();

    let recs = server.recorded_requests();
    let ios_hits = recs
        .iter()
        .filter(|r| r.path_only == "/cdn/ios_140.m4a")
        .count();
    let android_hits = recs
        .iter()
        .filter(|r| r.path_only == "/cdn/android_140.m4a")
        .count();
    // With 2 playable profiles (IOS, ANDROID), IOS is tried on skip=0 (plus ANDROID fallback if IOS fails?
    // Actually each profile's source only has its own stream: skip=0 -> IOS (1 hit), skip=1 -> ANDROID (1 hit),
    // skip=2 -> exhausted!). Neither is ever repeated via modulo wrap-around!
    assert_eq!(
        ios_hits, 1,
        "IOS must be tried exactly once without wrap-around"
    );
    assert_eq!(
        android_hits, 1,
        "ANDROID must be tried exactly once without wrap-around"
    );
}

#[tokio::test]
async fn m1_adaptive_video_itag299_403_recovers_via_ladder() {
    let server = MockHttpServer::start().await;
    let mut forbidden = RoutePayload::text("Forbidden", "text/plain");
    forbidden.status = 403;
    server.set_route("/cdn/v299.mp4", forbidden);

    let fallback_muxed = Mp4FixtureBuilder::new()
        .video(640, 360)
        .duration(1.0)
        .build_faststart();
    server.set_route(
        "/cdn/v18.mp4",
        RoutePayload::bytes(fallback_muxed.clone(), "video/mp4"),
    );

    let html = format!(
        r#"<!doctype html><html><head><title>Video 299 Recovery</title></head><body><script>
var ytInitialPlayerResponse = {{
  "playabilityStatus": {{ "status": "OK" }},
  "videoDetails": {{ "videoId": "VID299", "title": "Video 299 Recovery" }},
  "streamingData": {{
    "formats": [{{
      "itag": 18,
      "url": "{base}/cdn/v18.mp4",
      "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
      "width": 640,
      "height": 360,
      "bitrate": 500000,
      "contentLength": "{len18}"
    }}],
    "adaptiveFormats": [
      {{
        "itag": 299,
        "url": "{base}/cdn/v299.mp4",
        "mimeType": "video/mp4; codecs=\"avc1.64002A\"",
        "width": 1920,
        "height": 1080,
        "fps": 60,
        "bitrate": 5000000,
        "contentLength": "32768"
      }},
      {{
        "itag": 140,
        "url": "{base}/cdn/a140.m4a",
        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
        "bitrate": 128000,
        "contentLength": "4096"
      }}
    ]
  }}
}};
</script></body></html>"#,
        base = server.base_url,
        len18 = fallback_muxed.len()
    );
    server.set_route("/watch_v299", RoutePayload::text(&html, "text/html"));

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = RuvidConfig::default();
    cfg.download.output_dir = tmp.path().to_path_buf();
    let job = sample_job(
        format!("{}/watch_v299", server.base_url),
        tmp.path(),
        "1080p60",
    );

    let stages: Arc<Mutex<Vec<StageEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let stages_c = Arc::clone(&stages);
    let on_stage: StageCallback = Arc::new(move |ev| {
        stages_c.lock().unwrap().push(ev);
    });

    let outcome = execute_download_with_observers(&cfg, job, false, None, Some(on_stage))
        .await
        .expect("video fallback to itag-18 should succeed");
    assert_eq!(outcome.stream_id, "itag-18");
    assert_eq!(std::fs::read(&outcome.output_path).unwrap(), fallback_muxed);
    let stage_names: Vec<String> = stages
        .lock()
        .unwrap()
        .iter()
        .map(|s| s.stage.clone())
        .collect();
    assert!(stage_names.contains(&"http_status".to_string()));
    assert!(stage_names.contains(&"fallback".to_string()));
    assert!(stage_names.contains(&"done".to_string()));
}

#[tokio::test]
async fn m1_monotonic_progress_and_redacted_stages_under_403_failover_and_200_ignore_range() {
    let server = MockHttpServer::start().await;

    // Primary chunked video (1.5 MiB) succeeds on chunk 0 (~70% progress) then returns 403 on chunk 1!
    // Failover switches to itag-18 (500 KiB, honor_range=false) -> progress percentage must NEVER jump backward!
    let primary_size = 1_500_000usize;
    let primary_chunk0: Vec<u8> = vec![0xAA; primary_size];
    let mut chunk0_ok = RoutePayload::bytes(primary_chunk0, "video/mp4");
    chunk0_ok.honor_range = true;
    let mut chunk1_403 = RoutePayload::text("Forbidden", "text/plain");
    chunk1_403.status = 403;
    server.set_sequence("/cdn/primary_split.mp4", vec![chunk0_ok, chunk1_403]);

    let audio_140: Vec<u8> = vec![0x55; 4096];
    server.set_route(
        "/cdn/audio_140.m4a",
        RoutePayload::bytes(audio_140.clone(), "audio/mp4"),
    );

    let fallback_payload: Vec<u8> = (0..(500 * 1024)).map(|i| (i % 247) as u8).collect();
    let mut fb_route = RoutePayload::bytes(fallback_payload.clone(), "video/mp4");
    fb_route.honor_range = false; // Also exercises ServerIgnoredRange (200 OK) fallback!
    server.set_route("/cdn/fallback_18.mp4", fb_route);

    let html = format!(
        r#"<!doctype html><html><head><title>Monotonic Failover</title></head><body><script>
var ytInitialPlayerResponse = {{
  "playabilityStatus": {{ "status": "OK" }},
  "videoDetails": {{ "videoId": "MONO1", "title": "Monotonic Failover" }},
  "streamingData": {{
    "formats": [{{
      "itag": 18,
      "url": "{base}/cdn/fallback_18.mp4?expire=1764140000&ip=203.0.113.42&sig=FB_SECRET",
      "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
      "width": 640,
      "height": 360,
      "bitrate": 500000,
      "contentLength": "{fb_len}"
    }}],
    "adaptiveFormats": [
      {{
        "itag": 137,
        "url": "{base}/cdn/primary_split.mp4?expire=1764140000&ip=203.0.113.42&sig=SECRET_SIG&lsig=SECRET_LSIG&token=SECRET_TOKEN",
        "mimeType": "video/mp4; codecs=\"avc1.640028\"",
        "width": 1920,
        "height": 1080,
        "bitrate": 3000000,
        "contentLength": "{pri_len}"
      }},
      {{
        "itag": 140,
        "url": "{base}/cdn/audio_140.m4a?expire=1764140000&ip=203.0.113.42&sig=AUD_SECRET",
        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
        "bitrate": 128000,
        "contentLength": "{aud_len}"
      }}
    ]
  }}
}};
</script></body></html>"#,
        base = server.base_url,
        pri_len = primary_size,
        aud_len = audio_140.len(),
        fb_len = fallback_payload.len()
    );
    server.set_route("/watch_mono", RoutePayload::text(&html, "text/html"));

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = RuvidConfig::default();
    cfg.download.output_dir = tmp.path().to_path_buf();
    let mut job = sample_job(
        format!("{}/watch_mono", server.base_url),
        tmp.path(),
        "1080p",
    );
    job.jobs = 1;

    let pct_history: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let pct_c = Arc::clone(&pct_history);
    let on_progress: ProgressCallback = Arc::new(move |done, total| {
        if let Some(tot) = total.filter(|&t| t > 0) {
            let bp = ((u128::from(done) * 10_000) / u128::from(tot)).min(10_000) as u64;
            pct_c.lock().unwrap().push(bp);
        }
    });

    let stages: Arc<Mutex<Vec<StageEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let stages_c = Arc::clone(&stages);
    let on_stage: StageCallback = Arc::new(move |ev| {
        stages_c.lock().unwrap().push(ev);
    });

    let outcome =
        execute_download_with_observers(&cfg, job, false, Some(on_progress), Some(on_stage))
            .await
            .expect("fallback after partial primary failure must succeed");
    assert_eq!(outcome.stream_id, "itag-18");
    assert_eq!(
        std::fs::read(&outcome.output_path).unwrap(),
        fallback_payload
    );

    let bps = pct_history.lock().unwrap().clone();
    assert!(!bps.is_empty());
    assert_eq!(*bps.last().unwrap(), 10_000);
    for w in bps.windows(2) {
        assert!(w[0] <= w[1], "progress regressed across failover: {bps:?}");
    }

    let evs = stages.lock().unwrap().clone();
    let names: Vec<&str> = evs.iter().map(|e| e.stage.as_str()).collect();
    assert!(names.contains(&"resolve"));
    assert!(names.contains(&"client_select"));
    assert!(names.contains(&"http_status"));
    assert!(names.contains(&"fallback"));
    assert!(names.contains(&"download"));
    assert!(names.contains(&"done"));

    for ev in &evs {
        assert!(!ev.detail.contains("SECRET_SIG"), "leaked sig: {:?}", ev);
        assert!(!ev.detail.contains("SECRET_LSIG"), "leaked lsig: {:?}", ev);
        assert!(
            !ev.detail.contains("SECRET_TOKEN"),
            "leaked token: {:?}",
            ev
        );
        assert!(!ev.detail.contains("1764140000"), "leaked expire: {:?}", ev);
        assert!(!ev.detail.contains("203.0.113.42"), "leaked ip: {:?}", ev);
    }
}

#[tokio::test]
async fn m1_probe_loopback_all_403_stops_after_skip_zero() {
    let server = MockHttpServer::start().await;
    let mut forbidden = RoutePayload::text("Forbidden", "text/plain");
    forbidden.status = 403;

    server.set_route(
        "/watch",
        RoutePayload::text("<html><body>youtube.com</body></html>", "text/html"),
    );

    let base_c = server.base_url.clone();
    server.set_handler("/youtubei/v1/player", move |req| {
        let body: serde_json::Value =
            serde_json::from_slice(&req.body).unwrap_or(serde_json::Value::Null);
        let client_name = body
            .pointer("/context/client/clientName")
            .and_then(|v| v.as_str())
            .unwrap_or("UNKNOWN");
        let resp_json = serde_json::json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": { "videoId": "PROBE403", "title": "All 403 Probes" },
            "streamingData": {
                "formats": [],
                "adaptiveFormats": [{
                    "itag": 140,
                    "url": format!("{base_c}/cdn/{client_name}_140.m4a"),
                    "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                    "bitrate": 128000,
                    "contentLength": "32768"
                }]
            }
        });
        RoutePayload::text(&resp_json.to_string(), "application/json")
    });

    for client in [
        "ANDROID_VR",
        "IOS",
        "ANDROID",
        "WEB_EMBEDDED_PLAYER",
        "TVHTML5",
    ] {
        server.set_route(&format!("/cdn/{client}_140.m4a"), forbidden.clone());
    }

    let tmp = tempfile::tempdir().unwrap();
    let out_file = tmp.path().join("all_403.m4a");
    let assert_res = common::ruvid_cmd(tmp.path())
        .env("RUVID_PROBE_LOOPBACK", "1")
        .args([
            "get",
            &format!("{}/watch?v=PROBE403", server.base_url),
            "-f",
            "bestaudio",
            "-o",
            out_file.to_str().unwrap(),
        ])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&assert_res.get_output().stderr);
    assert!(
        stderr.contains("all Innertube stream probes forbidden"),
        "expected stream-probe exhaustion error, got: {stderr}"
    );

    let recs = server.recorded_requests();
    let innertube_calls = recs
        .iter()
        .filter(|r| r.path_only == "/youtubei/v1/player")
        .count();
    let cdn_probe_calls = recs
        .iter()
        .filter(|r| r.path_only.starts_with("/cdn/"))
        .count();
    assert_eq!(
        innertube_calls, 5,
        "all-403 probe exhaustion must stop after skip=0 (5 Innertube calls, not 25)"
    );
    assert_eq!(
        cdn_probe_calls, 5,
        "all-403 probe exhaustion must probe each of the 5 profiles exactly once (not 15)"
    );
}

#[tokio::test]
async fn m1_execute_download_with_control_cancels_promptly() {
    use ruvid::RuviError;
    use ruvid::downloader::engine::execute_download_with_control;
    use tokio_util::sync::CancellationToken;

    let server = MockHttpServer::start().await;
    let payload = vec![0x42u8; 64 * 1024];
    server.set_handler("/slow.mp4", move |_req| {
        std::thread::sleep(std::time::Duration::from_millis(400));
        RoutePayload::bytes(payload.clone(), "video/mp4")
    });

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = RuvidConfig::default();
    cfg.download.output_dir = tmp.path().to_path_buf();
    let job = sample_job(format!("{}/slow.mp4", server.base_url), tmp.path(), "best");

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        cancel_trigger.cancel();
    });

    let res = execute_download_with_control(&cfg, job, false, None, None, Some(cancel)).await;
    assert!(
        matches!(res, Err(RuviError::Cancelled(_))),
        "expected Cancelled error, got {res:?}"
    );

    // Also prove active HTTP single-stream GET & HLS segment GET cancel promptly (< 500ms)
    // even when the server stalls for 5 seconds after resolve succeeds.
    server.set_handler("/stalled_stream.mp4", move |req| {
        if req.headers.get("range").is_some_and(|r| r == "bytes=0-0") {
            let mut meta = RoutePayload::bytes(vec![0xAA; 4096], "video/mp4");
            meta.accept_ranges = false;
            meta.honor_range = false;
            meta
        } else {
            std::thread::sleep(std::time::Duration::from_secs(5));
            RoutePayload::bytes(vec![0xAA; 4096], "video/mp4")
        }
    });
    let cancel_http = CancellationToken::new();
    let cancel_http_t = cancel_http.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        cancel_http_t.cancel();
    });
    let t0 = std::time::Instant::now();
    let res_http = execute_download_with_control(
        &cfg,
        sample_job(
            format!("{}/stalled_stream.mp4", server.base_url),
            tmp.path(),
            "best",
        ),
        false,
        None,
        None,
        Some(cancel_http),
    )
    .await;
    assert!(
        matches!(res_http, Err(RuviError::Cancelled(_))),
        "expected Cancelled on stalled single stream, got {res_http:?}"
    );
    assert!(
        t0.elapsed() < std::time::Duration::from_millis(500),
        "stalled single-stream cancel took too long: {:?}",
        t0.elapsed()
    );

    server.set_route(
        "/stalled.m3u8",
        RoutePayload::text(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:4.0,\n/stalled_seg0.ts\n#EXT-X-ENDLIST\n",
            "application/vnd.apple.mpegurl",
        ),
    );
    server.set_handler("/stalled_seg0.ts", move |_req| {
        std::thread::sleep(std::time::Duration::from_secs(5));
        RoutePayload::bytes(b"TS".to_vec(), "video/mp2t")
    });
    let cancel_hls = CancellationToken::new();
    let cancel_hls_t = cancel_hls.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        cancel_hls_t.cancel();
    });
    let t1 = std::time::Instant::now();
    let res_hls = execute_download_with_control(
        &cfg,
        sample_job(
            format!("{}/stalled.m3u8", server.base_url),
            tmp.path(),
            "best",
        ),
        false,
        None,
        None,
        Some(cancel_hls),
    )
    .await;
    assert!(
        matches!(res_hls, Err(RuviError::Cancelled(_))),
        "expected Cancelled on stalled HLS segment, got {res_hls:?}"
    );
    assert!(
        t1.elapsed() < std::time::Duration::from_millis(500),
        "stalled HLS cancel took too long: {:?}",
        t1.elapsed()
    );
}
