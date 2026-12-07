# 02 — Mevcut Durum: "Yeni sürüm var mı?" Kontrolü / Bildirimi

Tarih: 24 Kasım 2026 · Kapsam: `ruvic/`, `ruvid/`, `ruvi-gui/`, `ruvi-native-host/`, `ruvitube/`, `installer/`, `scripts/`, `.github/workflows/`, `deny.toml`
Yöntem: yalnızca okuma + `rg` taraması. Hiçbir kaynak dosya değiştirilmedi; bu rapor dışında dosya yazılmadı.

**Sonuç (kısa): `existingUpdateCheck = false`.** Repoda çalışma zamanında "yeni sürüm var mı" diye soran, sürüm karşılaştıran veya kullanıcıya güncelleme bildirimi gösteren **tek satır kod yok**. Var olan tek şey, *kurulum anında* GitHub'ın `releases/latest/download` yolundan dosya indiren PowerShell kurulum betikleridir — bunlar sürüm sorgusu/karşılaştırması yapmaz, her çalıştırmada körlemesine en son ikiliyi indirir.

---

## 1) `rg` desen taraması

> Not (tekrarlanabilirlik): Bu makinede `rg.exe` PowerShell üzerinden çağrıldığında glob/tırnak argümanları bozulup **yanlış negatif** verdi (örn. `rg -n "fn main" --glob '*.rs'` → eşleşme yok, exit 1; oysa `ruvi-gui/src/main.rs:10` içinde var). Bu yüzden tüm taramalar `cmd /c "rg --no-config ..."` sarmalayıcısıyla, ripgrep 15.0.0 (PCRE2 10.45) ile koşuldu ve sonuçlar `Select-String`/dosya okumasıyla örneklendi.

Koşulan komut kalıbı (her desen için ayrı):
`cmd /c "rg --no-config -n -i --glob !target/** --glob !dist/** --glob !.git/** --glob !*.lock --glob !.zwork/** --glob !.zcode/** \"<DESEN>\" ."`

| Desen | Sonuç | Kanıt |
| :--- | :--- | :--- |
| `updater` | **0 eşleşme** | — |
| `self-update` | **0 eşleşme** | — |
| `check_version` | **0 eşleşme** | — |
| `new_version` | **0 eşleşme** | — |
| `api.github.com` | **0 eşleşme** | — |
| `ureq` | **0 eşleşme** | — |
| `guncelle` | 1 eşleşme, sadece doküman metni | `HANDOFF.md:82` ("... SVG panosu bu degerlere gore guncellendi") |
| `update` | Yalnızca alakasız anlamlar: ilerleme nesnesi (`ProgressUpdate`), MP4 `moov` yeniden yazımı, eframe `App::update`, eklenti `job.updatedAt` | `ruvic/src/backend/mod.rs:35`, `ruvic/src/backend/native/dual_mux.rs:2160`, `ruvi-gui/src/app.rs:2389`, `ruvitube/extension/background.js:213` |
| `releases/latest` | 5 eşleşme — hepsi **kurulum/indirme linki**, sürüm kontrolü değil | `README.md:30`, `README.md:31`, `ruvitube/installer/AllInOne.ps1:18`, `ruvitube/installer/RuviTube-AllInOne.cmd:23`, `ruvitube/installer/install-core.ps1:110` |
| `semver` | 2 eşleşme, ikisi de doküman | `RUVI_MASTER_ARCHITECTURE.md:285` (şema/semver politikası *önerisi*), `ruvitube/CHANGELOG.md:3` |
| `reqwest` | 70+ eşleşme (ağ motoru) | `ruvid/Cargo.toml:31`, `ruvid/src/resolver/mod.rs:146`, `deny.toml:43`, `deny.toml:46` |
| `http` | Çok sayıda (URL, `DirectHttp`, mock sunucular) | `ruvid/src/domain/media_source.rs:8`, `ruvid/src/resolver/mod.rs:337`, `ruvi-native-host/src/main.rs:1479` |

Ek olarak Türkçe varyantlar (`güncelleme`, `yeni sürüm`, `sürüm`) `ruvi-gui/src`, `ruvid/src`, `ruvic/src`, `ruvi-native-host/src` altında tarandı: **0 eşleşme**.

**Önemli negatif kanıt:** `releases/latest` geçen tek çalıştırılabilir akış kurulum betikleridir; bunlarda sürüm okuma/karşılaştırma yok — `ruvitube/installer/AllInOne.ps1:18` yalnızca `$BaseUrl` tanımlar ve dosya adları sabittir (`install-core.ps1:110` → `"$BaseUrl/$tool"`). Kurulu sürümü okuyup `latest` ile kıyaslayan hiçbir kod yok.

---

## 2) `ruvi-gui/` — UI teknolojisi ve uyarı gösterme yeri

**Teknoloji: `eframe` 0.31 + `egui` (native, WebView yok).** Kanıt: `ruvi-gui/Cargo.toml` → `eframe = "0.31"`, `[[bin]] name = "ruvi-studio"`; `ruvi-gui/src/main.rs:10` → `fn main() -> eframe::Result<()>`; `ruvi-gui/src/app.rs:2388-2389` → `impl eframe::App for RuviStudioApp { fn update(...) }`. Tauri/wry/slint/iced **yok**.

**Hazır uyarı yüzeyi: `error_banner: Option<String>`** — çizim tarafı hazır:
- Alan: `ruvi-gui/src/app.rs:495`
- Başlatma: `ruvi-gui/src/app.rs:597`
- Çizim: `ruvi-gui/src/app.rs:2257-2288` — `theme.error_banner_fill()/error_banner_stroke()` çerçevesi, uyarı ikonu (`icons::draw_warning_icon`), metin ve sağda **"Kapat"** düğmesi (`app.rs:2282`).
- Renkleri tanımlayan yer: `ruvi-gui/src/app.rs:392-401`.

Bu banner **hata semantiğiyle** (kırmızı stroke) bağlı: `error_banner.is_some()` → durum noktası kırmızı ve "Motor: Hata" (`app.rs:1927-1945`), başlık çubuğunda "Motor: Hata" pill'i (`app.rs:2021-2028`). Yani "yeni sürüm var" bilgisini *doğrudan* buraya basmak yanlış renk/semantik verir; ayrı bir `info_banner`/`update_notice` alanı veya nötr renkli bir varyant gerekir.

**Toast/snackbar/dialog/modal altyapısı yok.** `rg -i "toast|banner|notification|notify|dialog|snackbar|alert|modal|status_message|status_bar|message"` sonucu yalnızca `error_banner*` sembolleri ve `rx`/`tx` kanal mesajlarıdır; ayrı bir bildirim kuyruğu, zamanlayıcılı otomatik kapanan toast veya modal pencere yoktur.

**Sürüm gösterimi derleme zamanı sabiti** — ağdan gelen bir "en son sürüm" ile karşılaştırılabilecek dinamik bir alan mevcut değil:
- `ruvi-gui/src/app.rs:1163-1171` — Ayarlar sekmesi altbilgisi: `"RuviStudio v{}  |  ruvid v0.1.0 + ruvic v0.2.0 ..."` + `env!("CARGO_PKG_VERSION")`
- `ruvi-gui/src/app.rs:1954` — kenar çubuğu kartı: `format!("RuviStudio v{}", env!("CARGO_PKG_VERSION"))`
- `ruvi-gui/src/app.rs:1959` — sabit metin: `"ruvid v0.1.0 + ruvic v0.2.0"` (crate sürümlerinden türetilmiyor, elle yazılmış)
- `ruvi-gui/src/app.rs:2013` — başlık çubuğu sürüm pill'i: `format!("v{}", env!("CARGO_PKG_VERSION"))`
- `ruvi-gui/src/main.rs:12-20` — `--version` / `--help` CLI çıktısı.

**Uyarı göstermek için hazır yer özeti:** görsel olarak en uygun nokta başlık çubuğundaki canlı durum pill'inin yanı (`app.rs:2011-2035`) veya içerik alanının en üstü (`app.rs:2257` banner yuvası); Ayarlar sekmesi (`render_settings_tab`, `app.rs:1019`) ise "Sürüm & Güncelleme" kartı eklemek için doğal yer.

---

## 3) `ruvid/` (daemon değil) ve `ruvi-native-host/` (C# değil, Rust) iletişim kanalı

**`ruvid` bir daemon değil, tek seferlik CLI'dır.** `ruvid/src/main.rs:5-8` → `ruvid::app::run().await.as_process_exit_code()`; `ruvid/src/app.rs:27` `run()` fonksiyonu clap ile argüman ayrıştırıp `dispatch(cli).await` çağırır (`app.rs:60`). Sürekli açık bir süreç, soket, named pipe veya `serve` alt komutu yok.

**`ruvi-native-host` C# değil, Rust'tır** (`ruvi-native-host/Cargo.toml` → `name = "ruvi-native-host"`, `[[bin]] name = "NativeHost"`; `ruvi-native-host/src/main.rs:1141-1142` `#[tokio::main] async fn main()`). Çalışma zamanında C# NativeHost yoktur; `ruvi-native-host/` altında `.cs` dosyası bulunmuyor.

**Kanallar:**

| Bileşen çifti | Kanal | Kanıt |
| :--- | :--- | :--- |
| GUI ↔ `ruvid`/`ruvic` | **Kanal yok — aynı süreçte kütüphane çağrısı** | `ruvi-gui/Cargo.toml` → `ruvid = { path = "../ruvid" }`, `ruvic = { path = "../ruvic" }`; `ruvi-gui/src/app.rs:1394-1420` → `tokio` görevinde `ResolverRegistry::resolve(&ctx, &url).await`; `ruvi-gui/src/app.rs:1475`, `1612`, `2320` benzer doğrudan çağrılar |
| Eklenti ↔ NativeHost | **Chrome Native Messaging: stdin/stdout üzerinde 4 bayt little-endian uzunluk + JSON** | `ruvi-native-host/src/main.rs:167-190` (`write_native_frame`, `read_native_frame`: `len.to_le_bytes()`, `u32::from_le_bytes`), `main.rs:1149-1157` (`io::stdout()` + `io::stdin()` + `process_native_stream_sync`), `main.rs:30` `MAX_MESSAGE_BYTES = 1 MiB` |
| GUI ↔ NativeHost | **Yok** (GUI `NativeHost.exe`'yi çağırmıyor; yalnızca `powershell.exe`/`cmd.exe`/`explorer.exe` başlatıyor) | `ruvi-gui/src/app.rs:726`, `739`, `744`, `775`, `802` |
| Yerel HTTP | **Yok (kontrol kanalı olarak)**; yalnızca kurulum betiğinde Chrome DevTools Protokolü ve testlerde mock sunucu | `ruvitube/installer/install-core.ps1:267` (`http://127.0.0.1:{port}/json/version`), `install-core.ps1:345`; `ruvid/tests/common/mod.rs:49` `MockHttpServer` |

**GUI bu kanaldan sürüm bilgisini alabilir mi?**
- GUI'nin *daemon kanalı olmadığı* için "kanaldan sürüm alma" senaryosu bugün mevcut değil; GUI sürümü derleme anında biliyor (`env!("CARGO_PKG_VERSION")`).
- NativeHost tarafında **sürüm döndüren hazır bir mesaj var**: `"ping"` action → `PingResponse { ok, version: "2.1.0", engine: "ruvid+ruvic-rust", port: 0 }` (`ruvi-native-host/src/main.rs:1053-1075`). Ancak tüketici tarafı bu yanıtı **kullanmıyor**: eklenti `port.postMessage({ action: 'ping' })` gönderip gelen mesajın içeriğini yok sayarak yalnızca "canlı mı" sonucunu üretiyor (`ruvitube/extension/background.js:493-504`).
- Bilinmeyen action'lar hata döndürür (`main.rs:1100-1110`) — yani sürüm sorgusu için yeni bir action eklemek gerekir, hazır bir `version`/`latest_version` action'ı yok.

---

## 4) `ruvic` CLI'da sürüm basan yerler (banner)

Sürüm yazdıran kod **var ama yalnızca istek üzerine**; her çalıştırmada basılan bir başlangıç banner'ı yok.

- `ruvic/src/cli/args.rs:8-10` — clap `version, propagate_version = true` → `ruvic --version` çıktısı.
- `ruvic/src/cli/commands.rs:440` + `456-458` — `doctor`/`about` raporu: `println!("ruvic version: {} (engine={})", ...)`.
- `ruvid/src/cli/args.rs:8-10` — aynı şekilde `ruvid --version`.
- `ruvid/src/cli/commands.rs:483` + `495` — `handle_doctor`: `println!("ruvid version: {}", report.version)`.
- `ruvid/src/app.rs:34-35` — clap `DisplayHelp | DisplayVersion` hatası doğrudan yazdırılıp `Success` dönülüyor.
- Loglama **stderr**'e gidiyor (`ruvid/src/app.rs:19-24` `with_writer(std::io::stderr)` — satır 21), bu yüzden `--json` çıktısı kirlenmiyor.
- Hata durumunda `eprintln!("error: {msg}")` (`ruvid/src/app.rs:67`).

Yani güncelleme uyarısı için "her komutta stderr'e tek satır" eklemek teknik olarak mümkün ama bugün böyle bir yer yok; `ruvid`/`ruvic` çıktı sözleşmesi JSON modunda (`--json`) temiz kalacak şekilde tasarlanmış.

---

## 5) Ağ erişimi için mevcut bağımlılıklar ve `deny.toml` kısıtları

### Crate envanteri (özet)

| Crate | Manifest | Ağ/TLS/Serde durumu |
| :--- | :--- | :--- |
| `ruvid` | `ruvid/Cargo.toml:31-38` | `reqwest = { version = "0.12", default-features = false, features = ["charset","http2","json","rustls-tls","stream","system-proxy"] }`; `serde` + `serde_json`; `tokio` `net` feature'ı açık; `url`, `sha2`, `clap`, `indicatif`, `tracing`, `quick-xml`, `toml`, `directories` |
| `ruvic` | `ruvic/Cargo.toml` | **Ağ bağımlılığı yok** (saf yerel medya motoru); `serde`/`serde_json`, `tokio`, `thiserror`, `symphonia`/`rusty_mp3` (medya) |
| `ruvi-native-host` | `ruvi-native-host/Cargo.toml` | Doğrudan HTTP crate'i yok; `ruvid` + `ruvic` path bağımlılığı üzerinden `reqwest` grafiğe giriyor; `serde`, `serde_json`, `tokio` |
| `ruvi-gui` | `ruvi-gui/Cargo.toml` | Doğrudan HTTP crate'i **yok**; `eframe`, `ruvid`, `ruvic`, `serde`, `serde_json`, `tokio`, Windows için `windows-sys`, `raw-window-handle` |

### TLS sağlayıcısı ve serde

- **TLS: yalnızca `rustls`.** `Cargo.lock` doğrulaması (isim eşleşmesi taraması):
  - `ruvid/Cargo.lock:1186` `reqwest 0.12.28`, `:1263` `rustls 0.23.46`, `:636` `hyper-rustls 0.27.10`, `:1370` `serde_json 1.0.154`
  - `ruvi-gui/Cargo.lock:3207` `reqwest 0.12.28`, `:3312` `rustls 0.23.46`, `:1773` `hyper-rustls 0.27.10`, `:3503` `serde_json 1.0.154`
  - `ruvi-native-host/Cargo.lock` içinde de `reqwest`, `rustls`, `hyper-rustls`, `serde_json` var; `ruvic/Cargo.lock` içinde yalnızca `serde_json` (ağ yok).
  - Dört lockfile'da da `openssl-sys`, `native-tls` **yok** (isim taraması boş döndü).
- **serde/serde_json: dört crate'te de mevcut** (`ruvid`, `ruvic`, `ruvi-native-host`, `ruvi-gui` manifestleri). Yani yeni bir HTTP çağrısının JSON yanıtını ayrıştırmak için ek bağımlılık gerekmez.

### `deny.toml` politika metni ve yeni bir HTTP crate'e etkisi

Okunan satırlar (`deny.toml`):
- `:12-30` lisans allowlist'i: `0BSD, Apache-2.0, Apache-2.0 WITH LLVM-exception, BSD-2-Clause, BSD-3-Clause, BSL-1.0, CC0-1.0, CDLA-Permissive-2.0, ISC, MIT, MPL-2.0, OFL-1.1, Ubuntu-font-1.0, Unicode-3.0, Unlicense, Zlib` (`confidence-threshold = 0.8`).
- `:32-35` `[bans]`: `multiple-versions = "warn"`, `wildcards = "deny"`, `highlight = "all"`.
- `:42-49` koşulsuz `deny`: `openssl-sys`, `native-tls`, `schannel` (gerekçeleriyle).
- `:51-55` `[sources]`: `unknown-registry = "deny"`, `unknown-git = "deny"`, `allow-registry = ["https://github.com/rust-lang/crates.io-index"]`, `allow-git = []`.
- `:5-11` `[graph]` hedefleri `x86_64-pc-windows-msvc` + `x86_64-unknown-linux-gnu`, `all-features = true`.

Etki analizi (politika metninden çıkarım):
1. **Yeni crate crates.io'dan gelmeli** (git bağımlılığı veya özel registry `deny`). `ureq`, `minreq`, `attohttpc` gibi adaylar crates.io'da mevcut olduğu için kaynak engeline takılmaz.
2. **Lisans allowlist'te olmalı** — MIT/Apache-2.0 çift lisanslı crate'ler (ureq gibi) sorunsuz. Fakat `ureq` varsayılan olarak `rustls` yerine kendi TLS seçimini kullanır; `native-tls`/`schannel` feature'ı açılırsa `:42-49` ihlali olur ve `scripts/verify-all.ps1:116` de lockfile'da native TLS gördüğünde **FAIL** verir.
3. **Çoklu sürüm (`multiple-versions = "warn"`)** build'i kırmaz, ama `cargo deny check` çıktısında uyarı üretir: ikinci bir HTTP yığını (`ureq` → `rustls` farklı sürümü, `http`/`url`/`ring` çakışmaları) eklemek grafiği büyütür. `ruvid` zaten `reqwest 0.12 + rustls 0.23` taşıdığı için **yeni crate eklemek yerine mevcut `reqwest`'i (veya GUI için `ruvid` üzerinden dolaylı erişimi) kullanmak politika açısından en ucuz yol**.
4. **`wildcards = "deny"`** → yeni bağımlılık sürümü `*` ile yazılamaz, açık sürüm aralığı gerekir.
5. `[advisories]` `ignore = []` → yeni crate'in bilinen açığı (RUSTSEC) varsa CI `cargo deny check` adımında yakalanır (`.github/workflows/ci.yml` içinde tavsiye denetimi var; tek workflow `ci.yml`).

> Not: `cargo deny check` bu oturumda **çalıştırılmadı** (cargo-deny kurulu/çağrılmadı); yukarıdaki madde 1-5 `deny.toml` metninin doğrudan okunmasına dayanan *çıkarımdır*, ölçülmüş sonuç değildir.

---

## 6) Sonuç

**`existingUpdateCheck = false`**

Gerekçe:
1. `updater`, `self-update`, `check_version`, `new_version`, `api.github.com`, `ureq` desenleri **0 eşleşme**.
2. `releases/latest` yalnızca kurulum betiklerinde indirme URL'si olarak geçiyor (`AllInOne.ps1:18`, `install-core.ps1:110`, `RuviTube-AllInOne.cmd:23`, `README.md:30-31`); kurulu sürümü okuyup karşılaştıran kod yok.
3. GUI'de sürüm bilgisi derleme zamanı sabiti (`app.rs:1166`, `1954`, `2013`) — dinamik "en son sürüm" alanı yok; bildirim yüzeyi sadece hata banner'ı (`app.rs:2257-2288`).
4. Ne `ruvid`/`ruvic` bir daemon (tek seferlik CLI), ne de GUI ile aralarında IPC var (aynı süreçte kütüphane çağrısı: `ruvi-gui/Cargo.toml`, `app.rs:1394-1420`); NativeHost yalnızca Chrome native messaging framing'i konuşuyor (`main.rs:167-190`).
5. `ping` yanıtı sürüm alanı taşıyor (`main.rs:1065`) ama eklenti bu alanı okumuyor (`background.js:493-504`) — sürüm *raporlama* bile tüketicisiz.

## Hazır altyapı (yeni özellik için kullanılabilir parçalar)

| İhtiyaç | Hazır olan | Kanıt |
| :--- | :--- | :--- |
| HTTPS + JSON istemcisi | `reqwest 0.12` (rustls, `json`, `stream`) — GUI'de dolaylı, `ruvid`'de doğrudan | `ruvid/Cargo.toml:31-38`, `ruvi-gui/Cargo.lock:3207` |
| JSON (de)serileştirme | `serde` + `serde_json` dört crate'te | manifestler; `ruvi-gui/Cargo.toml` `[dependencies]` |
| UI'da uyarı yuvası | `error_banner: Option<String>` + çerçeve + "Kapat" | `app.rs:495`, `2257-2288` |
| Kalıcı ayar yeri | Ayarlar sekmesi kartları (`theme.render_card`) | `app.rs:1019-1160` |
| Sürüm gösterimi | Başlık pill'i, kenar çubuğu kartı, Ayarlar altbilgisi | `app.rs:2013`, `1954`, `1165` |
| NativeHost sürüm mesajı | `ping` → `version: "2.1.0"` | `main.rs:1053-1075` |
| Kurulum kanalı | `releases/latest/download` tabanlı indirici betikler | `AllInOne.ps1:18`, `install-core.ps1:110` |
| Sürüm kaynağı | `CARGO_PKG_VERSION` (4 crate) | `ruvid/Cargo.toml:3`, `ruvic/Cargo.toml:3`, `ruvi-native-host/Cargo.toml:3`, `ruvi-gui/Cargo.toml:3` |

## Dikkat edilmesi gereken tutarsızlıklar (güncelleme özelliği için risk)

- **NativeHost sürümü iki yerde farklı:** `ruvi-native-host/Cargo.toml:3` → `2.0.0`, ama `--version` çıktısı ve `ping` yanıtı elle yazılmış `"2.1.0"` (`ruvi-native-host/src/main.rs:1144`, `main.rs:1065`). README `2.0.0` diyor (`README.md:57`). Tek doğruluk kaynağı yok — sürüm karşılaştırması yapacak bir özellik için önce bu birleştirilmeli.
- **GUI'de motor sürümleri sabit metin:** `"ruvid v0.1.0 + ruvic v0.2.0"` (`app.rs:1959`, `1165`) crate sürümlerinden türetilmiyor; `ruvid`/`ruvic` sürümü arttığında ekran yanlış kalır.
- **Release otomasyonu yok:** `.github/workflows/` altında yalnızca `ci.yml` var; sürüm etiketi → GitHub Release üreten bir workflow bulunmuyor. `dist/` çıktısı yerel `scripts/build-release.ps1` ile üretiliyor (`-Version` parametresi varsayılan `0.2.0`). Güncelleme kontrolü `releases/latest` üzerinden yapılacaksa bu boru hattının önce kurulması gerekir.
- **`ruvic`'te ağ yığını yok** (`ruvic/Cargo.lock` sadece `serde_json` taşıyor); güncelleme kontrolü `ruvic` içine konursa yeni HTTP bağımlılığı `deny.toml` lisans/TLS politikasından geçmek zorunda.
