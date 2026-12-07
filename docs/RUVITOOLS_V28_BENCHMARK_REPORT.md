# RuviTools v2.8.0 vs. `yt-dlp` + `FFmpeg` + `Deno` — Kapsamlı Kıyaslama Raporu

> **Ölçüm Tarihi:** 2026-12-07 · **Ortam:** Windows x64 (Release LTO) · **Motor:** %100 Saf Rust (`rustls`, harici ikili yok)  
> **Görsel Pano (SVG):** [ruvitools_v28_comparison_dashboard.svg](charts/ruvitools_v28_comparison_dashboard.svg) · **PDF Rapor:** [RUVITOOLS_V28_BENCHMARK_REPORT.pdf](RUVITOOLS_V28_BENCHMARK_REPORT.pdf)

![RuviTools v2.8.0 Kıyaslama Panosu](charts/ruvitools_v28_comparison_dashboard.svg)

---

## 1. Yönetici Özeti

**RuviTools v2.8.0**, harici `yt-dlp`, `ffmpeg`, `ffprobe`, `deno` veya `openssl-sys` bağımlılığı olmadan çalışan dört modüllü saf Rust medya ekosistemidir (`ruvid`, `ruvic`, `ruvihost`, `ruvi-studio` + `RuviTube Studio MV3`).

- **Boyut:** Tüm CLI + Native Host (`ruvid.exe` + `ruvic.exe` + `ruvihost.exe`) toplam **22.53 MB** (`ruvi-studio.exe` masaüstü GUI dahil **34.30 MB**). Karşılaştırmalı `yt-dlp` + `FFmpeg` + `FFprobe` + `Deno` yığını **~423 MB** (**18.8x daha büyük**).
- **Başlangıç Hızı:** `ruvihost.exe` **9.83 ms**, `ruvid.exe` **13.44 ms** soğuk başlangıç (PyInstaller tabanlı `yt-dlp.exe` için tipik **450–1,200 ms**).
- **Dönüşüm & Remux Hızı:** 3:38 uzunluğundaki 5.58 MB M4A → 320 kbps MP3 dönüşümü **2.02 sn** (~108x gerçek zamanlı); 50.3 MB MP4 faststart remux **42.36 ms** (~1,187 MB/sn) ve yalnızca **3.53 MB** özel RAM.
- **Dürüst Kısıt:** YouTube'un son dönemde bazı videolarda zorunlu kıldığı **JS n-signature / PO Token** korumalarında `yt-dlp + deno` (tam JS çalışma zamanı + çerez desteğiyle) daha geniş kapsama sahiptir. RuviTools ise sıfır JS motoru ve sıfır harici ikili ilkesiyle hız, boyut, bellek ve tek tık tarayıcı/masaüstü deneyiminde öne çıkar.

---

## 2. Ölçülen Performans ve Boyut Tablosu

| Metrik | RuviTools v2.8.0 (Saf Rust) | `yt-dlp` + `FFmpeg` + `Deno` | Fark / Avantaj |
|---|---:|---:|---|
| **`ruvihost.exe` (in-process `ruvid`+`ruvic`)** | **7.76 MB** | — | Tek ikili Native Messaging |
| **`ruvid.exe` (in-process `ruvic` dahil)** | **9.60 MB** | ~18 MB (`yt-dlp`) + ~125 MB (`deno`) | ~14.9x daha küçük |
| **`ruvic.exe` (Saf Rust medya motoru)** | **5.17 MB** | ~280 MB (`ffmpeg` + `ffprobe`) | ~54x daha küçük |
| **`ruvi-studio.exe` (Win11 `egui` Masaüstü GUI)** | **11.77 MB** | Yok (3. parti GUI gerekir) | Yerleşik masaüstü stüdyo |
| **Toplam CLI + Host Boyutu** | **22.53 MB** | **~423 MB** | **18.8x daha küçük** |
| **Soğuk Başlangıç (`ruvihost` / `ruvid`)** | **9.83 ms / 13.44 ms** | **450 – 1,200 ms** | **~45x – 80x daha hızlı** |
| **MP3 320 kbps Dönüşüm (3:38 / 5.58 MB M4A)** | **2.02 sn** (~108x RT) | ~1.8 – 2.5 sn (+ alt süreç başlatma) | Süreç içi, 0 alt süreç |
| **50.3 MB MP4 Faststart Remux** | **42.36 ms** (~1,187 MB/sn) | ~55 – 90 ms (+ alt süreç) | **3.53 MB** özel RAM |
| **Canlı YouTube DASH 16 Parça + Remux** | **1.54 sn** · **10.83 MB RAM** | Python + Deno + FFmpeg süreçleri | Düşük bellek & sıfır IPC |

---

## 3. Kapsamlı Mimari ve Modül Kıyaslaması

| Alan | RuviTools v2.8.0 | `yt-dlp` + `FFmpeg` + `Deno` |
|---|---|---|
| **Masaüstü Ortamı** | Yerleşik Win11 `ruvi-studio.exe` (DWM Mica, koyu tema, 4 sekme) + tek satır `irm \| iex` kurulum | Yalnızca terminal (CLI); harici GUI ve PATH yönetimi gerekir |
| **Tarayıcı Eklentisi & Genel Medya Yakalama** | **RuviTube Studio MV3 (v2.8.0):** YouTube + tüm web sitelerinde `HLS .m3u8`, `DASH .mpd`, `MP4`, `WAV`, `M4A`, `VTT` yakalama, canlı **Arka Plan Günlüğü**, DRM koruması | Yerleşik tarayıcı eklentisi yok |
| **Erişilebilirlik & UX** | Türkçe/İngilizce arayüz, tek tık format/kalite seçimi, indirme ortasında iptal, ardışık kuyruk | Güçlü ama teknik CLI bayrakları gerektirir |
| **Paralel İndirme** | Yerleşik HTTP/2 + `rustls` `--jobs 1..16`, `ETag` tabanlı `.checkpoint.json`, çoklu-WAN failover, `svpuc=1`/`rqh=1` uyarlaması | Fragment paralelliği (`-N`); HTTP Range paralelliği için harici `aria2c` gerekir |
| **Konteyner & Ses İşleme** | Saf Rust MP4/WebM/MPEG-TS probe, DASH fMP4/WebM mux, milisaniye trim, Symphonia + MP3/WAV, ID3v2.3 & iTunes kapak | FFmpeg: her türlü video/ses kodeğinde tam yeniden kodlama (transcode) ve filtre grafiği |
| **YouTube Koruma / JS Challenge** | 5 anonim Innertube profili (`ANDROID_VR`, `IOS`, `ANDROID`, `WEB_EMBEDDED_PLAYER`, `TVHTML5`) — bazı videolarda PO Token / çerez gerekebilir | `Deno` JS motoru + `--cookies-from-browser` ile en yüksek uyumluluk |
| **Güvenlik & Tedarik Zinciri** | `%100 rustls`, `deny.toml`, SSRF & DRM koruması, **246/246** test PASS, `verify-all.ps1` **21/21 PASS** | Python + C/C++ + Deno karma yığını |

---

## 4. Arka Plan İşleri Neden Bazen Uzun Görünüyor? (Teknik Not)

- **Dönüşüm/Remux tarafı çok hızlıdır** (MP3: ~2 sn, MP4 remux: ~42 ms).
- Süreyi uzatan tek durum, YouTube'un bazı videolarda anonim Innertube profillerine `HTTP 403` dönüp `ruvid`'in sırayla yedek istemci profillerini ve alternatif akışları denemesidir.
- **Çözüm yolu:** Yeni eklenen **Arka Plan Günlüğü** paneli artık hangi istemcinin ne döndüğünü anlık gösterir; sonraki adımda isteğe bağlı tarayıcı çerezi (`Cookie`) iletimi eklenerek bu 403'ler de tek denemede aşılabilir.
