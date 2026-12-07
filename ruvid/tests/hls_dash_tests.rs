mod common;

use common::{MockHttpServer, RoutePayload};
use predicates::prelude::*;

#[tokio::test]
async fn hls_vod_variant_selection_ordered_join_subtitles_and_drm_rejection() {
    let server = MockHttpServer::start().await;

    let master_m3u8 = include_str!("fixtures/hls/master.m3u8");
    let media_720_m3u8 = include_str!("fixtures/hls/media_720p.m3u8");
    let drm_m3u8 = include_str!("fixtures/hls/drm.m3u8");

    server.set_route(
        "/hls/master.m3u8",
        RoutePayload::text(master_m3u8, "application/vnd.apple.mpegurl"),
    );
    server.set_route(
        "/hls/720p/playlist.m3u8",
        RoutePayload::text(media_720_m3u8, "application/vnd.apple.mpegurl"),
    );
    server.set_route(
        "/hls/720p/seg0.ts",
        RoutePayload::bytes(b"SEG0-".to_vec(), "video/mp2t"),
    );
    server.set_route(
        "/hls/720p/seg1.ts",
        RoutePayload::bytes(b"SEG1-".to_vec(), "video/mp2t"),
    );
    server.set_route(
        "/hls/720p/seg2.ts",
        RoutePayload::bytes(b"SEG2".to_vec(), "video/mp2t"),
    );
    server.set_route(
        "/hls/subs/en.vtt",
        RoutePayload::text(
            "WEBVTT\n\n00:00:00.000 --> 00:00:02.000\nHello\n",
            "text/vtt",
        ),
    );
    server.set_route(
        "/hls/drm.m3u8",
        RoutePayload::text(drm_m3u8, "application/vnd.apple.mpegurl"),
    );

    let tmp = tempfile::tempdir().unwrap();

    // 1. Inspect master playlist with `info`
    common::ruvid_cmd(tmp.path())
        .args([
            "info",
            &format!("{}/hls/master.m3u8", server.base_url),
            "--json",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("hls-720p"))
        .stdout(predicate::str::contains("hls-1080p"));

    // 2. Download 720p variant + subtitles; verify exact ordered assembly
    let hls_out = tmp.path().join("hls_720p.ts");
    common::ruvid_cmd(tmp.path())
        .args([
            "get",
            &format!("{}/hls/master.m3u8", server.base_url),
            "-f",
            "720p",
            "--jobs",
            "3",
            "--subtitles",
            "--subtitles-lang",
            "en",
            "-o",
            hls_out.to_str().unwrap(),
            "--json",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""chunks_total": 3"#));

    assert_eq!(std::fs::read(&hls_out).unwrap(), b"SEG0-SEG1-SEG2");
    let sub_out = tmp.path().join("hls_720p.en.vtt");
    assert!(sub_out.exists());
    assert!(std::fs::read_to_string(sub_out).unwrap().contains("WEBVTT"));

    // 3. Reject DRM playlist with exit code 4
    common::ruvid_cmd(tmp.path())
        .args([
            "get",
            &format!("{}/hls/drm.m3u8", server.base_url),
            "-o",
            tmp.path().join("drm.ts").to_str().unwrap(),
        ])
        .assert()
        .code(4);
}

#[tokio::test]
async fn dash_vod_segment_template_assembly_and_drm_rejection() {
    let server = MockHttpServer::start().await;

    let mpd_xml = include_str!("fixtures/dash/vod.mpd");
    let drm_mpd_xml = include_str!("fixtures/dash/drm.mpd");

    server.set_route(
        "/dash/vod.mpd",
        RoutePayload::text(mpd_xml, "application/dash+xml"),
    );
    server.set_route(
        "/dash/v720/init.mp4",
        RoutePayload::bytes(b"INIT:".to_vec(), "video/mp4"),
    );
    server.set_route(
        "/dash/v720/seg-001.m4s",
        RoutePayload::bytes(b"M1:".to_vec(), "video/mp4"),
    );
    server.set_route(
        "/dash/v720/seg-002.m4s",
        RoutePayload::bytes(b"M2".to_vec(), "video/mp4"),
    );
    server.set_route(
        "/dash/drm.mpd",
        RoutePayload::text(drm_mpd_xml, "application/dash+xml"),
    );

    let tmp = tempfile::tempdir().unwrap();
    let dash_out = tmp.path().join("dash.mp4");

    common::ruvid_cmd(tmp.path())
        .args([
            "get",
            &format!("{}/dash/vod.mpd", server.base_url),
            "-f",
            "v720",
            "--jobs",
            "2",
            "-o",
            dash_out.to_str().unwrap(),
            "--json",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""stream_id": "v720""#));

    assert_eq!(std::fs::read(&dash_out).unwrap(), b"INIT:M1:M2");

    // Reject DRM ContentProtection MPD with exit code 4
    common::ruvid_cmd(tmp.path())
        .args(["info", &format!("{}/dash/drm.mpd", server.base_url)])
        .assert()
        .code(4);
}

#[tokio::test]
async fn playlist_selection_and_skip_errors_work() {
    let server = MockHttpServer::start().await;
    server.set_route(
        "/catalog.m3u",
        RoutePayload::text(
            "#EXTM3U\n#EXTINF:10,First Clip\n/c1.mp4\n#EXTINF:10,Broken Clip\n/missing.mp4\n#EXTINF:10,Third Clip\n/c3.mp4\n",
            "audio/x-mpegurl",
        ),
    );
    server.set_route(
        "/c1.mp4",
        RoutePayload::bytes(b"CLIP1".to_vec(), "video/mp4"),
    );
    server.set_route(
        "/c3.mp4",
        RoutePayload::bytes(b"CLIP3".to_vec(), "video/mp4"),
    );

    let tmp = tempfile::tempdir().unwrap();
    let pl_out = tmp.path().join("playlist_out");

    common::ruvid_cmd(tmp.path())
        .args([
            "playlist",
            &format!("{}/catalog.m3u", server.base_url),
            "--items",
            "1-3",
            "--concurrency",
            "2",
            "--skip-errors",
            "-o",
            pl_out.to_str().unwrap(),
            "--json",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""succeeded": 2"#))
        .stdout(predicate::str::contains(r#""failed": 1"#));
}

#[tokio::test]
async fn hls_audio_rendition_fmp4_pairs_dual_stream_and_ts_stays_muxed_fallback() {
    use common::synthetic_media::Mp4FixtureBuilder;
    use ruvid::domain::stream::{ByteRangeSpec, StreamKind};
    use ruvid::resolver::ResolveContext;
    use ruvid::resolver::hls::media_playlist::parse_media_playlist;
    use ruvid::resolver::registry::ResolverRegistry;

    // 1. Unit check: #EXT-X-MAP BYTERANGE="len@offset" parsing
    let map_m3u8 = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"512@128\"\n#EXTINF:4.0,\nseg0.m4s\n#EXT-X-ENDLIST\n";
    let parsed_map = parse_media_playlist(
        &url::Url::parse("https://example.com/hls/v.m3u8").unwrap(),
        map_m3u8,
    )
    .unwrap();
    assert_eq!(parsed_map.container_ext, "mp4");
    assert_eq!(
        parsed_map.init_segment_url.as_deref(),
        Some("https://example.com/hls/init.mp4")
    );
    assert_eq!(
        parsed_map.init_byte_range,
        Some(ByteRangeSpec {
            offset: 128,
            length: 512
        })
    );

    // 2. Integration: fMP4 master with #EXT-X-MEDIA:TYPE=AUDIO emits Video (mp4) + Audio (m4a) pairs and remuxes cleanly
    let server = MockHttpServer::start().await;
    let mut v_builder = Mp4FixtureBuilder::new();
    v_builder.audio = None;
    v_builder.duration_seconds = 4.0;
    let v_mp4 = v_builder.build_faststart();
    let v_mdat = v_mp4
        .windows(4)
        .position(|w| w == b"mdat")
        .expect("video mdat")
        - 4;
    let (v_init, v_seg) = v_mp4.split_at(v_mdat);

    let mut a_builder = Mp4FixtureBuilder::new();
    a_builder.video = None;
    a_builder.is_m4a = true;
    a_builder.duration_seconds = 4.0;
    let a_m4a = a_builder.build_faststart();
    let a_mdat = a_m4a
        .windows(4)
        .position(|w| w == b"mdat")
        .expect("audio mdat")
        - 4;
    let (a_init, a_seg) = a_m4a.split_at(a_mdat);

    server.set_route(
        "/fmp4/master.m3u8",
        RoutePayload::text(
            "#EXTM3U\n#EXT-X-VERSION:7\n\
             #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",LANGUAGE=\"en\",NAME=\"English\",DEFAULT=YES,URI=\"/fmp4/audio_en.m3u8\"\n\
             #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",LANGUAGE=\"tr\",NAME=\"Turkish\",DEFAULT=NO,URI=\"/fmp4/audio_tr.m3u8\"\n\
             #EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720,CODECS=\"avc1.64001f,mp4a.40.2\",AUDIO=\"aud\"\n\
             /fmp4/video_720.m3u8\n",
            "application/vnd.apple.mpegurl",
        ),
    );
    server.set_route(
        "/fmp4/video_720.m3u8",
        RoutePayload::text(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"/fmp4/v_init.mp4\"\n#EXTINF:4.0,\n/fmp4/v_seg0.m4s\n#EXT-X-ENDLIST\n",
            "application/vnd.apple.mpegurl",
        ),
    );
    server.set_route(
        "/fmp4/audio_en.m3u8",
        RoutePayload::text(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"/fmp4/a_init.mp4\"\n#EXTINF:4.0,\n/fmp4/a_seg0.m4s\n#EXT-X-ENDLIST\n",
            "application/vnd.apple.mpegurl",
        ),
    );
    server.set_route(
        "/fmp4/audio_tr.m3u8",
        RoutePayload::text(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"/fmp4/a_init.mp4\"\n#EXTINF:4.0,\n/fmp4/a_seg0.m4s\n#EXT-X-ENDLIST\n",
            "application/vnd.apple.mpegurl",
        ),
    );
    server.set_route(
        "/fmp4/v_init.mp4",
        RoutePayload::bytes(v_init.to_vec(), "video/mp4"),
    );
    server.set_route(
        "/fmp4/v_seg0.m4s",
        RoutePayload::bytes(v_seg.to_vec(), "video/mp4"),
    );
    server.set_route(
        "/fmp4/a_init.mp4",
        RoutePayload::bytes(a_init.to_vec(), "audio/mp4"),
    );
    server.set_route(
        "/fmp4/a_seg0.m4s",
        RoutePayload::bytes(a_seg.to_vec(), "audio/mp4"),
    );

    let ctx = ResolveContext::build("ruvid-test/1.0", 5, 10, None, &[], true, 1).unwrap();
    let fmp4_src =
        ResolverRegistry::resolve(&ctx, &format!("{}/fmp4/master.m3u8", server.base_url))
            .await
            .unwrap();
    assert!(
        fmp4_src
            .streams
            .iter()
            .any(|s| s.kind == StreamKind::Video && s.container == "mp4")
    );
    assert!(fmp4_src.streams.iter().any(|s| {
        s.kind == StreamKind::Audio && s.container == "m4a" && s.language.as_deref() == Some("tr")
    }));

    let tmp = tempfile::tempdir().unwrap();
    let fmp4_out = tmp.path().join("fmp4_muxed.mp4");
    common::ruvid_cmd(tmp.path())
        .args([
            "get",
            &format!("{}/fmp4/master.m3u8", server.base_url),
            "-o",
            fmp4_out.to_str().unwrap(),
            "--json",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("hls-720p-0+hls-audio-0"));
    assert!(fmp4_out.is_file());
    let out_bytes = std::fs::read(&fmp4_out).unwrap();
    assert_eq!(&out_bytes[4..8], b"ftyp");

    // 3. Integration: MPEG-TS master with #EXT-X-MEDIA:TYPE=AUDIO must stay VideoAudio ("ts") fallback
    server.set_route(
        "/ts/master.m3u8",
        RoutePayload::text(
            "#EXTM3U\n#EXT-X-VERSION:4\n\
             #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",LANGUAGE=\"en\",NAME=\"English\",DEFAULT=YES,URI=\"/ts/audio.m3u8\"\n\
             #EXT-X-STREAM-INF:BANDWIDTH=1200000,RESOLUTION=1280x720,AUDIO=\"aud\"\n\
             /ts/video.m3u8\n",
            "application/vnd.apple.mpegurl",
        ),
    );
    server.set_route(
        "/ts/video.m3u8",
        RoutePayload::text(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:4.0,\n/ts/v0.ts\n#EXT-X-ENDLIST\n",
            "application/vnd.apple.mpegurl",
        ),
    );
    server.set_route(
        "/ts/audio.m3u8",
        RoutePayload::text(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:4.0,\n/ts/a0.ts\n#EXT-X-ENDLIST\n",
            "application/vnd.apple.mpegurl",
        ),
    );
    server.set_route(
        "/ts/v0.ts",
        RoutePayload::bytes(b"TS_MUXED_BYTES".to_vec(), "video/mp2t"),
    );

    let ts_src = ResolverRegistry::resolve(&ctx, &format!("{}/ts/master.m3u8", server.base_url))
        .await
        .unwrap();
    assert_eq!(ts_src.streams.len(), 1);
    assert_eq!(ts_src.streams[0].kind, StreamKind::VideoAudio);
    assert_eq!(ts_src.streams[0].container, "ts");
}

#[tokio::test]
async fn hls_ext_x_map_byterange_sends_range_header_for_init_segment() {
    let server = MockHttpServer::start().await;
    // Init payload sits at bytes 3..=7 ("INIT:") inside a larger file
    let mut init_container = RoutePayload::bytes(b"PADINIT:TRAILING".to_vec(), "video/mp4");
    init_container.honor_range = true;
    server.set_route("/br/combined.mp4", init_container);
    server.set_route(
        "/br/seg0.m4s",
        RoutePayload::bytes(b"SEG0".to_vec(), "video/mp4"),
    );
    server.set_route(
        "/br/playlist.m3u8",
        RoutePayload::text(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"/br/combined.mp4\",BYTERANGE=\"5@3\"\n#EXTINF:4.0,\n/br/seg0.m4s\n#EXT-X-ENDLIST\n",
            "application/vnd.apple.mpegurl",
        ),
    );

    let tmp = tempfile::tempdir().unwrap();
    let out_mp4 = tmp.path().join("byterange_init.mp4");
    common::ruvid_cmd(tmp.path())
        .args([
            "get",
            &format!("{}/br/playlist.m3u8", server.base_url),
            "-o",
            out_mp4.to_str().unwrap(),
            "--json",
        ])
        .assert()
        .success();

    assert_eq!(std::fs::read(&out_mp4).unwrap(), b"INIT:SEG0");
    let init_reqs: Vec<_> = server
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path_only == "/br/combined.mp4")
        .collect();
    assert_eq!(init_reqs.len(), 1);
    assert_eq!(
        init_reqs[0].headers.get("range").map(String::as_str),
        Some("bytes=3-7")
    );
}
