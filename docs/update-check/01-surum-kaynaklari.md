# RuviTools — Sürüm Bilgisi Kaynakları ve Release Hattı Haritası

Tarih: 24 Kasım 2026 · Kapsam: salt okuma taraması (`git`, dosya okuma). Hiçbir dosya değiştirilmedi.
Kanıt biçimi: `dosya:satır`. Komut çıktıları için komut ve çıktı birlikte verilmiştir.

---

## 0. Özet (kritik çelişkiler)

| Konu | Durum |
| --- | --- |
| Sürüm numarası tek kaynak mı? | **Hayır.** En az 9 farklı yerde ayrı ayrı yazılı; hiçbiri diğerinden türetilmiyor. |
| Otomatik release iş akışı var mı? | **Yok.** `.github/workflows/` içinde tek dosya `ci.yml`; tag/release tetikleyicisi yok, `gh release` / `softprops` kullanımı yok. |
| NativeHost sürümü tutarlı mı? | **Hayır.** `Cargo.toml` 2.0.0, `ping` yanıtı 2.1.0, README tablosu 2.0.0. |
| Eklenti ZIP adı tutarlı mı? | **Hayır.** `build-release.ps1` `v2.0.0` adıyla üretiyor; `manifest.json` 2.2.0; README/AllInOne `v2.2.0` arıyor. |
| Çalışan bir güncelleme kontrolü var mı? | **Yok** (bkz. §6). |
| Repoda tag | Yalnızca `v2.2.0` (`git tag -l` → `v2.2.0`). |

---

## 1. Sürüm numarası kaynakları

### 1.1 Rust crate manifestleri (`[package] version`)

| Dosya:satır | Değer |
| --- | --- |
| `ruvic/Cargo.toml:3` | `version = "0.2.0"` |
| `ruvid/Cargo.toml:3` | `version = "0.1.0"` |
| `ruvi-gui/Cargo.toml:3` | `version = "0.1.0"` (ikili adı `ruvi-studio`, `ruvi-gui/Cargo.toml:14`) |
| `ruvi-native-host/Cargo.toml:3` | `version = "2.0.0"` (ikili adı `NativeHost`, `:10`) |

**Not:** `ruvi-native-host` bir **.csproj değil, Rust crate'idir.** `Get-ChildItem -Recurse -Filter *.csproj` çıktısı boş döndü; `NativeHost.exe` `ruvi-native-host/Cargo.toml:10` (`name = "NativeHost"`) ile üretiliyor. Yani "C# NativeHost" tanımı sürüm kaynağı açısından geçerli değil: sürüm Rust manifestinde.

Workspace yok: kökte `Cargo.toml` bulunmuyor (`Get-ChildItem -Recurse -Filter *.toml` → `deny.toml`, 4 crate manifesti, 2 `rust-toolchain.toml`). Her crate bağımsız sürümleniyor.

### 1.2 Derleme zamanı sürüm kullanımı (`env!("CARGO_PKG_VERSION")`)

- `ruvic/src/cli/commands.rs:440`, `ruvid/src/cli/commands.rs:483` — `--version`/JSON çıktısındaki `version` alanı.
- `ruvic/src/backend/native/mod.rs:35,39` — motor sürümü.
- `ruvid/src/assembly/handoff.rs:109`.
- `ruvi-gui/src/main.rs:13,19`, `ruvi-gui/src/app.rs:1166,1954,2013` — başlık/altbilgi.

### 1.3 Sabit yazılmış (manifest'ten türetilmeyen) sürüm metinleri

- `ruvi-native-host/src/main.rs:1065` — `PingResponse.version = "2.1.0"` (`handle_sync_message`, `"ping"` dalı, `:1062-1068`). **Manifestteki 2.0.0 ile çelişiyor.** Test de bu sabiti doğruluyor: `ruvi-native-host/src/main.rs:1412` `assert_eq!(responses[0]["version"], json!("2.1.0"))`.
- `ruvi-gui/src/app.rs:1165` — `"RuviStudio v{}  |  ruvid v0.1.0 + ruvic v0.2.0 ..."` (yalnızca kendi sürümü `env!` ile, diğer ikisi sabit).
- `ruvi-gui/src/app.rs:1959` — `RichText::new("ruvid v0.1.0 + ruvic v0.2.0")`.

### 1.4 Tarayıcı eklentisi manifestleri

| Dosya:satır | Değer |
| --- | --- |
| `ruvitube/extension/manifest.json:4` | `"version": "2.2.0"` (Chrome/Chromium) |
| `ruvitube/extension/manifest.firefox.json:4` | `"version": "2.2.0"` (Firefox) |

Eklenti kendi sürümünü yalnızca gösterim için okuyor: `ruvitube/extension/options.js:57` ve `ruvitube/extension/popup.js:32` (`chrome.runtime.getManifest().version`). Karşılaştırma/kontrol yok.

### 1.5 Paketleyici ve installer betikleri

| Dosya:satır | Değer / anlam |
| --- | --- |
| `scripts/build-release.ps1:6` | `[string]$Version = '0.2.0'` — **varsayılan, elle geçilen parametre**; hiçbir manifestten okunmuyor. |
| `scripts/build-release.ps1:28` | Banner: `"RuviTools Release Packager v$Version"` |
| `scripts/build-release.ps1:102` | `RuviTube-v2.0.0-chrome.zip` — **sabit** (`$Version` kullanılmıyor) |
| `scripts/build-release.ps1:115` | `RuviTube-v2.0.0-firefox.zip` — **sabit** |
| `scripts/build-release.ps1:136` | `"RuviTools-v$Version-win64-portable.zip"` |
| `scripts/build-release.ps1:141` | `"RuviTools-v$Version-win64.msi"` |
| `installer/RuviTools.wxs:5` | `Version="$(var.Version)"` — MSI sürümü `wix -d Version=...` ile dışarıdan geliyor (`build-release.ps1:153`) |
| `ruvitube/installer/AllInOne.ps1:18` | `$BaseUrl = 'https://github.com/mtahiryilmazz/RuviTools/releases/latest/download'` |
| `ruvitube/installer/AllInOne.ps1:19` | `$Tools = @('NativeHost.exe','ruvid.exe','ruvic.exe')` |
| `ruvitube/installer/AllInOne.ps1:30,52` | `User-Agent = 'RuviTube-AllInOne/2.2.0'` — sabit |
| `ruvitube/installer/AllInOne.ps1:46,50` | `"$BaseUrl/RuviTube-v2.2.0-chrome.zip"` — chunk adı sabit yazılı |
| `ruvitube/installer/RuviTube-AllInOne.cmd:23,29,35` | Aynı `$BaseUrl = .../releases/latest/download`, `User-Agent .../2.2.0` (cmd içine gömülü PS bloğu) |
| `ruvitube/installer/install-core.ps1:110` | `"https://github.com/mtahiryilmazz/RuviTools/releases/latest/download/$tool"` — dosya adı sabit, sürüm yok |
| `ruvitube/installer/Install-GUI.ps1:1` | Başlık `# GeTube v2.0.0 — GUI kurulum sihirbazı` |
| `ruvitube/installer/Install-GUI.ps1:22` | `$title.Text = 'RuviTube v2.0  ·  Saf Rust (ruvid + ruvic) Kurulumu'` |
| `ruvitube/installer/Install.ps1`, `Uninstall.ps1`, `launch.ps1` | Sürüm bilgisi yok (yalnız `install-core.ps1`'i dot-source eder: `Install.ps1:12-18`, `Uninstall.ps1:10-16`, `launch.ps1:7`) |

### 1.6 README / dokümanlar

| Dosya:satır | İçerik |
| --- | --- |
| `README.md:55` | `ruvic` → **0.2.0** |
| `README.md:56` | `ruvid` → 0.1.0 |
| `README.md:57` | `NativeHost` → **2.0.0** |
| `README.md:58` | `ruvi-gui` (RuviStudio) → 0.1.0 |
| `README.md:59` | RuviTube eklentisi → **2.2.0** |
| `README.md:61` | `scripts/build-release.ps1 -Version 0.2.0` → `dist/RuviTools-v0.2.0-win64.msi` + `.zip` |
| `README.md:30` | `.../releases/latest/download/RuviTube-v2.2.0-chrome.zip` — ad sabit |
| `README.md:31` | `.../releases/latest` |
| `README.md:19` | `irm https://mtahiryilmazz.github.io/ruvi.txt \| iex` |
| `README.md:26` | `curl -fsSL https://mtahiryilmazz.github.io/ruvi.cmd -o ...` |
| `ruvitube/CHANGELOG.md:5` | Son başlık `## [1.2.0] — 2026-11-13` (2.0/2.2 sürümleri changelog'a işlenmemiş) |
| `ruvitube/README.txt:1` | `GeTube v1.2.0 — tek tıkla kurulum ...` |
| `ruvitube/README.txt:47` | `ALL-IN-ONE KURULUM (v1.2.0)` |

**README rozeti yok.** `README.md:1-11` yalnız logo + başlık + `<strong>` satırı; `shields.io` / `badge` / `img.shields` eşleşmesi `README.md` içinde bulunmadı (grep: `badge|shields|version|Version|releases|v0\.|v2\.|tag` → yalnız yukarıdaki satırlar). Sürüm bilgisi rozet değil, düz tablo (`README.md:53-59`).

---

## 2. `scripts/build-release.ps1` akışı

Okunan dosya: `scripts/build-release.ps1` (169 satır).

**Parametreler** (`:5-10`): `-Version` (varsayılan `0.2.0`), `-WithMimalloc`, `-SkipBuild`, `-SkipMsi`.

**Sürüm kaynağı:** yalnız parametre (`:6`). `Cargo.toml`, `manifest.json` veya git tag **okunmuyor** — dosyada `git`, `Select-String`, `ConvertFrom-Json` ile manifest okuma yok.

**Adımlar**

1. `:21-26` crate tablosu: `ruvid→ruvid.exe`, `ruvic→ruvic.exe`, `ruvi-native-host→NativeHost.exe`, `ruvi-gui→ruvi-studio.exe`.
2. `:30-43` `-SkipBuild` değilse her crate için `cargo build --release --manifest-path <crate>/Cargo.toml` (+ `--features mimalloc`); hata → `throw`.
3. `:46-49` `dist/staging` silinir; `bin`, `extension`, `portable` ve `ruvitube/bin` oluşturulur.
4. `:52-58` derlenmiş exe'ler `staging/bin`'e kopyalanır; eksikse `throw` (`:55`).
5. `:60-70` `NativeHost.exe`, `ruvid.exe`, `ruvic.exe` → `ruvitube/bin/`, SHA256 kaynak/hedef karşılaştırması, uyuşmazsa `throw` (`:66-68`).
6. `:73-92` Native Messaging manifestleri **betik içinde gömülü** üretilir: `com.ruvitube.nativehost.json` (Chrome, `allowed_origins` = `chrome-extension://npbogohemcamnnhpmbnialffkfkbeimn/`) ve `com.ruvitube.nativehost.firefox.json` (`allowed_extensions` = `ruvitube@ruvitools.dev`). `"path": "NativeHost.exe"` göreli.
7. `:95` eklenti dosyaları `staging/extension`'a kopyalanır.
8. `:97-104` Chrome ZIP: `manifest.firefox.json` çıkarılır → `dist/RuviTube-v2.0.0-chrome.zip`.
9. `:106-117` Firefox ZIP: `manifest.firefox.json` → `manifest.json` olarak taşınır → `dist/RuviTube-v2.0.0-firefox.zip`.
10. `:119-138` portable staging: 4 exe + `README.md`/`BENCHMARK_REPORT.md` (`:124`) + `ruvitube/extension`, `ruvitube/installer`, `ruvitube/bin` → `dist/RuviTools-v$Version-win64-portable.zip`.
11. `:140-162` MSI: `wix --acceptEula wix7 build -arch x64 -d Version=... -d BinDir=... -d ExtDir=... -d IconPath=... -out dist/RuviTools-v$Version-win64.msi installer/RuviTools.wxs`; `wix.exe` yoksa `throw` (`:144-146`). `-SkipMsi` ile atlanır.
12. `:164-169` `dist/` altındaki **tüm** dosyalar için ad, boyut, SHA256 listelenir (imzalama/adlandırma sonrası adım yok).

**Üretilen artefakt adları**

- `dist/RuviTools-v<Version>-win64.msi` (`:141`)
- `dist/RuviTools-v<Version>-win64-portable.zip` (`:136`)
- `dist/RuviTube-v2.0.0-chrome.zip` (`:102`, sabit)
- `dist/RuviTube-v2.0.0-firefox.zip` (`:115`, sabit)

**Önemli:** Eklenti ZIP'lerinin adı `$Version`'dan bağımsız olarak `v2.0.0` kalıyor; ayrıca ZIP içine giren `manifest.json` sürümü 2.2.0 (`ruvitube/extension/manifest.json:4`). Yani artefakt adı ile içerik sürümü ayrışmış durumda.

**`dist/` durumu (yerel, gitignore'da):** `dist/` `.gitignore:9` ile hariç tutulmuş, yani bu dosyalar repoda değil. Yerel dizinde (`Get-ChildItem dist -File`): `RuviTools-v0.1.0-win64-portable.zip`, `RuviTools-v0.1.0-win64.msi`, `RuviTools-v0.1.0-win64.wixpdb`, `RuviTools-v2.2.0-win64-portable.zip`, `RuviTube-v2.0.0-chrome.zip`, `RuviTube-v2.0.0-firefox.zip`, `RuviTube-v2.2.0-chrome.zip`. Dikkat: `RuviTools-v2.2.0-win64-portable.zip` üretilmiş ama `v2.2.0` MSI yok (muhtemelen `-SkipMsi` ile koşulmuş); `v0.1.0` MSI ise mevcut betiğin varsayılanıyla (0.2.0) üretilemez — daha eski bir koşudan kalmış.

---

## 3. `.github/workflows/`

Dizin içeriği (`ls .github/workflows`): **yalnız `ci.yml`** (3120 B). Başka workflow yok.

`ci.yml`:

- Tetikleyiciler (`:3-8`): `push` → `branches: [main, master]`; `pull_request` → aynı dallar; `workflow_dispatch`. **`tags` filtresi yok, `release:` olayı yok.**
- `rust` işi (`:14-55`): matris `ruvid` (ubuntu+windows), `ruvic` (ubuntu+windows), `ruvi-native-host` (windows), `ruvi-gui` (windows) → `cargo fmt --check` (`:49`), `cargo clippy -D warnings` (`:52`), `cargo test` (`:55`).
- `cargo-deny` işi (`:57-78`): 4 crate, `EmbarkStudios/cargo-deny-action@v2`, `--all-features --config deny.toml`.
- `differential-ffmpeg` işi (`:80-105`): ffmpeg kurup `RUVIC_DIFF=1` ile `--test differential_ffmpeg_tests`, sonra `cargo bench --no-run`.
- `scripts-and-extension` işi (`:107-119`): `.\scripts\verify-all.ps1 -SkipRust`.

**Sonuç:** hiçbir workflow release oluşturmuyor; `gh release`, `softprops/action-gh-release`, `actions/create-release`, `upload-release-asset`, artefakt yükleme (`actions/upload-artifact`) **yok**. `Get-ChildItem -Recurse -Include *.ps1,*.md,*.yml,*.cmd | Select-String 'gh release|softprops|action-gh-release|gh api|git tag'` çıktısı **boş** — tag biçimi de betiklerde tanımlı değil; tek örnek elle atılmış `v2.2.0` etiketi.

**Bilinen tag:** `git tag -l` → `v2.2.0`; `git ls-remote --tags origin` → `e652b0a... refs/tags/v2.2.0`. Tag, `feat(ruvitube): v2.2.0 All-in-One installer...` commit'ine (23 Kas 2026 15:48) işaret ediyor; `main` ise `5b3aad6` (ruvic 0.2.0 hazırlığı) — yani **ruvic 0.2.0 işi tag'lenmemiş**. Uzak dallar: `main`, `copilot/harden-security-and-ci` (aynı commit). `gh-pages` dalı **yok**.

---

## 4. Kullanıcı kurulum betiklerinin sürümü alma biçimi

| Giriş noktası | Sürüm/URL davranışı |
| --- | --- |
| `README.md:19` `irm https://mtahiryilmazz.github.io/ruvi.txt \| iex` | **Sabit URL, sürüm yok.** `ruvi.txt` repoda bulunmuyor (kök dizinde `ruvi.*` yok; `gh-pages` dalı yok) → içerik repodan doğrulanamıyor. |
| `README.md:26` `curl ... /ruvi.cmd` | Aynı; `ruvi.cmd` de repoda yok. |
| `ruvitube/installer/AllInOne.ps1` | İkili dosyalar **`releases/latest/download/<ad>`** (`:18,24`) — sürüm numarası URL'de yok, "latest" etiketine bağlı. Ancak **eklenti ZIP adı sabit**: `RuviTube-v2.2.0-chrome.zip` (`:46`) — release'te bu adda dosya yoksa indirme başarısız olur (uyarıya düşer, `:66-70`, native host kaydı yine tamamlanır). |
| `ruvitube/installer/RuviTube-AllInOne.cmd` | Aynı mantık: `latest/download` (`:23`), sabit UA `2.2.0` (`:35`); eklenti ZIP adımı yok. |
| `ruvitube/installer/install-core.ps1` (Install.ps1 / Uninstall.ps1 / launch.ps1 / Install-GUI.ps1 çekirdeği) | Önce **yerel** `bin` klasöründen kopyalar (`:102-108`); yoksa `latest/download/<tool>` (`:110-111`). Sürüm numarası hiç geçmiyor. |
| `ruvitube/installer/Install-GUI.ps1` | Yalnız kozmetik sabit sürüm metni (`:1`, `:22` "v2.0.0" / "v2.0"); indirme mantığı `install-core.ps1`'ten. |
| `installer/RuviTools.wxs` | MSI sürümü dışarıdan `-d Version=` ile (`:5`); kendi başına çalıştırılabilir kurulum değil, `build-release.ps1` girdisi. |

Özet: kullanıcıya giden tüm yollar **`latest` + sabit dosya adı** kullanıyor; hiçbiri sürüm numarasını parametre olarak almıyor, hiçbiri kurulu sürümü kaydetmiyor (`AllInOne.ps1` yalnız UA'da 2.2.0 taşıyor; `install-core.ps1` `$AppDir`'e sürüm dosyası yazmıyor — `:124-...` manifest kaydı sürüm içermiyor).

---

## 5. GitHub Releases'te hangi sürümler var — repo kanıtı

Repodan **doğrulanabilen**:

- Tag listesi: `v2.2.0` (tek tag).
- README `releases/latest` bağlantıları (`README.md:30-31`) ve `RuviTube-v2.2.0-chrome.zip` adı → en az bir 2.2.0 artefaktı beklentisi.
- Root'ta `CHANGELOG.md` **yok**; changelog yalnız `ruvitube/CHANGELOG.md` (son giriş 1.2.0, `:5`) ve derleme logları — sürüm geçmişi repoda tutulmuyor.
- `docs/` içinde sürüm listesi/CHANGELOG yok (yalnız `karsilastirma-raporu.md`, `ROADMAP_COMPARISON.md`, SVG grafikler).

**Yani:** "GitHub Releases sayfasında şu an hangi release'ler var" sorusunun kesin yanıtı **repoda iz yok** (release kaydı, changelog veya artefakt listesi yok). Yalnız `v2.2.0` tag'i ve README'nin `latest` varsayımı kanıt; release sayfasında v0.1.0/v0.2.0 gibi ek release olup olmadığı **doğrulanamadı** (bu görevde GitHub API'sine istek atılmadı).

---

## 6. Şu an çalışan bir güncelleme kontrolü var mı?

**Yok.** Aranan ve bulunmayanlar:

- Rust kaynaklarında (`ruvic/src`, `ruvid/src`, `ruvi-gui/src`, `ruvi-native-host/src`) güncelleme kontrolü: `Select-String 'update|Update'` + `check|latest|release|version` filtresi → **0 eşleşme**. `releases/latest`, `api.github.com`, `reqwest` ile sürüm sorgusu yok.
- GUI'de "Güncelleme ara" menüsü/dizesi: `ruvi-gui/src` içinde `Güncelle|güncelle|Check for update|updater` → **0 eşleşme**.
- Eklentide: `background.js:501` yalnız `{action:'ping'}` atıyor; yanıt `:493-495` içinde `finish({ ok: true })` ile **sürüm alanı okunmadan** kapatılıyor. `options.js:57` / `popup.js:32` sürümü sadece gösteriyor. `releases/latest` / `api.github` eklenti JS'lerinde yok.
- NativeHost `ping` yanıtı sürüm döndürüyor (`main.rs:1065`) ama hiçbir istemci bunu karşılaştırmıyor.

Dolayısıyla bugün kullanıcıya "yeni sürüm var" diyen hiçbir mekanizma yok; güncelleme yalnız kullanıcı `irm|iex` veya AllInOne'ı yeniden çalıştırdığında `latest` üzerinden "sessizce üzerine yazma" şeklinde oluyor.

---

## 7. Sürüm kaynaklarının tam listesi (kontrol listesi)

1. `ruvic/Cargo.toml:3` = 0.2.0
2. `ruvid/Cargo.toml:3` = 0.1.0
3. `ruvi-gui/Cargo.toml:3` = 0.1.0
4. `ruvi-native-host/Cargo.toml:3` = 2.0.0
5. `ruvi-native-host/src/main.rs:1065` = 2.1.0 (ping)
6. `ruvitube/extension/manifest.json:4` = 2.2.0
7. `ruvitube/extension/manifest.firefox.json:4` = 2.2.0
8. `scripts/build-release.ps1:6` = 0.2.0 (varsayılan)
9. `scripts/build-release.ps1:102,115` = 2.0.0 (ZIP adları)
10. `ruvitube/installer/AllInOne.ps1:30,46,50,52` = 2.2.0
11. `ruvitube/installer/RuviTube-AllInOne.cmd:35` = 2.2.0
12. `ruvitube/installer/Install-GUI.ps1:1,22` = 2.0.0 / 2.0
13. `README.md:55-59` = 0.2.0 / 0.1.0 / 2.0.0 / 0.1.0 / 2.2.0
14. `README.md:61` = 0.2.0
15. `ruvitube/CHANGELOG.md:5` = 1.2.0 (son)
16. `ruvitube/README.txt:1,47` = 1.2.0
17. `ruvi-gui/src/app.rs:1165,1959` = ruvid 0.1.0 + ruvic 0.2.0 (sabit)
18. `installer/RuviTools.wxs:5` = `$(var.Version)`
19. git tag: `v2.2.0` (yalnız)

Tek doğruluk kaynağı (single source of truth) yok; 19 noktadan 14'ü elle yazılmış sabit.
