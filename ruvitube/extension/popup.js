/* RuviTube Studio — Original MV3 Popup Controller */
'use strict';

const SETTINGS_KEY = 'ruvitube.settings';
const JOBS_KEY = 'ruvitube.jobs';
const VALID_JOBS = [1, 2, 4, 8, 16];
const $ = id => document.getElementById(id);

const TR = {
  popupLast: 'İndirme Kuyruğu',
  popupIdle: 'Bekleyen indirme yok',
  popupJobs: 'Paralel Range Parçaları (--jobs)',
  popupSettings: 'Ayarlar',
  popupFolder: 'Klasörü Aç',
  statusDone: 'Tamamlandı',
  statusError: 'Hata'
};

const YT_VIDEO_FORMATS = [
  { value: 'Video', label: 'Otomatik (Video)' },
  { value: 'MP4', label: 'MP4 Konteyner' },
  { value: 'WEBM', label: 'WebM Konteyner' }
];

const YT_AUDIO_FORMATS = [
  { value: 'MP3', label: 'MP3' },
  { value: 'M4A', label: 'M4A (Orijinal AAC)' },
  { value: 'OPUS', label: 'Opus (WebM)' },
  { value: 'WAV', label: 'WAV (Kayıpsız PCM)' }
];

const YT_BASE_VIDEO_QUALITIES = [
  { value: 'best', label: 'En iyi (best)' },
  { value: 'h264', label: 'MP4 H.264 (h264)' },
  { value: '2160p', label: '4K · 2160p' },
  { value: '1440p', label: '2K · 1440p' },
  { value: '1080p60', label: '1080p60' },
  { value: '1080p', label: '1080p' },
  { value: '720p', label: '720p' },
  { value: '480p', label: '480p' },
  { value: '360p', label: '360p' }
];

const YT_MP3_QUALITIES = [
  { value: '320kbps', label: 'MP3 320k' },
  { value: '256kbps', label: 'MP3 256k' },
  { value: '192kbps', label: 'MP3 192k' },
  { value: '128kbps', label: 'MP3 128k' },
  { value: 'vbr', label: 'MP3 VBR' }
];

const state = {
  targetTabId: null,
  targetUrl: '',
  targetTitle: '',
  isYouTube: false,
  ytMode: 'video',
  probedStreams: [],
  drmDetected: false,
  tabMedia: []
};

function normalizeJobs(raw) {
  const n = Math.round(Number(raw));
  if (!Number.isFinite(n)) return 4;
  if (VALID_JOBS.includes(n)) return n;
  return Math.min(16, Math.max(1, n));
}

function applyI18n() {
  document.querySelectorAll('[data-i18n]').forEach(node => {
    const msg = TR[node.dataset.i18n];
    if (msg) node.textContent = msg;
  });
  document.documentElement.lang = 'tr';
  $('version').textContent = 'v' + chrome.runtime.getManifest().version;
}

function formatBytes(bytes) {
  const b = Number(bytes) || 0;
  if (b <= 0) return '';
  if (b >= 1024 * 1024 * 1024) return (b / (1024 * 1024 * 1024)).toFixed(2) + ' GB';
  if (b >= 1024 * 1024) return (b / (1024 * 1024)).toFixed(1) + ' MB';
  return Math.max(1, Math.round(b / 1024)) + ' KB';
}

function normalizeYouTubeWatchUrl(rawUrl) {
  try {
    const u = new URL(rawUrl);
    const host = u.hostname.replace(/^(www|m|music)\./i, '').toLowerCase();
    if (host === 'youtu.be') {
      const id = u.pathname.split('/')[1];
      return id ? `https://www.youtube.com/watch?v=${encodeURIComponent(id)}` : null;
    }
    if (host === 'youtube.com' || host === 'youtube-nocookie.com') {
      const v = u.searchParams.get('v');
      if (u.pathname.startsWith('/watch') && v) {
        return `https://www.youtube.com/watch?v=${encodeURIComponent(v)}`;
      }
      const m = /^\/(shorts|live|embed)\/([\w-]+)/.exec(u.pathname);
      if (m) return `https://www.youtube.com/watch?v=${encodeURIComponent(m[2])}`;
    }
  } catch (_) {}
  return null;
}

async function resolveTargetTab() {
  const params = new URLSearchParams(location.search);
  const tabIdParam = params.get('tabId');
  const pageParam = params.get('page');

  if (tabIdParam && /^\d+$/.test(tabIdParam)) {
    const id = Number(tabIdParam);
    const tab = await chrome.tabs.get(id).catch(() => null);
    if (tab) return tab;
  }

  if (pageParam) {
    const tabs = await chrome.tabs.query({}).catch(() => []);
    const matched = tabs.find(t => t.url && t.url.startsWith(pageParam));
    if (matched) return matched;
  }

  const active = await chrome.tabs.query({ active: true, currentWindow: true }).catch(() => []);
  if (active && active[0]) return active[0];
  const lastFocused = await chrome.tabs.query({ active: true, lastFocusedWindow: true }).catch(() => []);
  return (lastFocused && lastFocused[0]) || null;
}

/* ----------------------------------------------------------- Host & Update */

async function checkHostStatus() {
  const pill = $('hostStatus');
  const label = pill.querySelector('.host-label');
  const banner = $('setupBanner');
  try {
    const res = await chrome.runtime.sendMessage({ action: 'check_native_host' });
    if (res && res.ok) {
      pill.className = 'host-pill ok';
      label.textContent = res.version ? `Motor v${res.version}` : 'Motor Hazır';
      banner.hidden = true;
    } else {
      pill.className = 'host-pill err';
      label.textContent = 'Motor Yok';
      banner.hidden = false;
      if (res && res.error) $('setupDetail').textContent = res.error;
    }
  } catch (_) {
    pill.className = 'host-pill err';
    label.textContent = 'Motor Yok';
    banner.hidden = false;
  }
}

$('btnInstallHost').addEventListener('click', async () => {
  const btn = $('btnInstallHost');
  btn.disabled = true;
  try {
    const res = await chrome.runtime.sendMessage({ action: 'download_all_in_one' });
    btn.textContent = res && res.ok ? '✓ İndirildi — dosyayı açın' : 'Hata — tekrar deneyin';
  } catch (_) {
    btn.textContent = 'Hata — tekrar deneyin';
  }
  setTimeout(() => {
    btn.disabled = false;
    btn.textContent = 'All-in-One İndir';
  }, 3500);
});

$('btnRecheckHost').addEventListener('click', () => {
  checkHostStatus();
});

async function initUpdateBanner() {
  try {
    const stored = await chrome.storage.local.get(['ruvitube.updateInfo', 'ruvitube.updateInstallError']);
    const updateInfo = stored && stored['ruvitube.updateInfo'];
    if (updateInfo && updateInfo.version) {
      $('updateVersionText').textContent = 'v' + updateInfo.version;
      $('updateBanner').hidden = false;
      if (stored['ruvitube.updateInstallError']) {
        $('updateInstructions').textContent = 'Otomatik kurulum tamamlanamadı: ' + stored['ruvitube.updateInstallError'];
      }
      $('btnDownloadUpdate').onclick = () => {
        chrome.tabs.create({ url: updateInfo.downloadUrl || 'https://github.com/mtahiryilmazz/RuviTools/releases/latest' });
      };
    }
  } catch (_) {}
}

/* ------------------------------------------------------------- YouTube UI */

function populateSelect(selectEl, options, preferredValue) {
  selectEl.textContent = '';
  for (const opt of options) {
    const node = document.createElement('option');
    node.value = opt.value;
    node.textContent = opt.label;
    selectEl.appendChild(node);
  }
  if (preferredValue && options.some(o => o.value === preferredValue)) {
    selectEl.value = preferredValue;
  }
}

function renderYouTubeControls(preserveQuality) {
  const fmtSelect = $('ytFormatSelect');
  const qSelect = $('ytQualitySelect');
  const prevFmt = fmtSelect.value;
  const prevQ = preserveQuality ? qSelect.value : '';

  $('btnModeVideo').classList.toggle('active', state.ytMode === 'video');
  $('btnModeAudio').classList.toggle('active', state.ytMode === 'audio');

  if (state.ytMode === 'video') {
    populateSelect(fmtSelect, YT_VIDEO_FORMATS, ['Video', 'MP4', 'WEBM'].includes(prevFmt) ? prevFmt : 'Video');
    const qOpts = YT_BASE_VIDEO_QUALITIES.slice();
    if (Array.isArray(state.probedStreams)) {
      const seen = new Set(qOpts.map(o => o.value));
      for (const s of state.probedStreams) {
        if (!s || (s.kind !== 'video' && s.kind !== 'videoaudio') || !s.id) continue;
        const idStr = String(s.id).toLowerCase();
        if (!/^itag-\d+/.test(idStr) || seen.has(idStr)) continue;
        seen.add(idStr);
        const h = s.height ? `${s.height}p` : '';
        const cont = s.container ? String(s.container).toUpperCase() : '';
        const kbps = s.bandwidth_bps ? `${Math.round(s.bandwidth_bps / 1000)}k` : '';
        qOpts.push({
          value: idStr,
          label: [idStr, h, cont, kbps].filter(Boolean).join(' · ')
        });
      }
    }
    populateSelect(qSelect, qOpts, prevQ || 'best');
  } else {
    populateSelect(fmtSelect, YT_AUDIO_FORMATS, ['MP3', 'M4A', 'OPUS', 'WAV'].includes(prevFmt) ? prevFmt : 'MP3');
    syncAudioQualityOptions(fmtSelect.value, prevQ);
  }
}

function syncAudioQualityOptions(formatValue, preferredQuality) {
  const qSelect = $('ytQualitySelect');
  if (formatValue === 'MP3') {
    populateSelect(qSelect, YT_MP3_QUALITIES, preferredQuality || '320kbps');
  } else {
    populateSelect(qSelect, [{ value: 'original', label: `${formatValue} Orijinal` }], 'original');
  }
}

$('btnModeVideo').addEventListener('click', () => {
  state.ytMode = 'video';
  renderYouTubeControls(false);
});

$('btnModeAudio').addEventListener('click', () => {
  state.ytMode = 'audio';
  renderYouTubeControls(false);
});

$('ytFormatSelect').addEventListener('change', () => {
  const fmt = $('ytFormatSelect').value;
  if (['MP3', 'M4A', 'OPUS', 'WAV'].includes(fmt)) {
    state.ytMode = 'audio';
    $('btnModeVideo').classList.remove('active');
    $('btnModeAudio').classList.add('active');
    syncAudioQualityOptions(fmt, '');
  } else {
    if (state.ytMode !== 'video') {
      state.ytMode = 'video';
      renderYouTubeControls(false);
      $('ytFormatSelect').value = fmt;
    }
  }
});

$('btnProbeYt').addEventListener('click', async () => {
  const btn = $('btnProbeYt');
  const ytUrl = normalizeYouTubeWatchUrl(state.targetUrl) || state.targetUrl;
  if (!ytUrl) return;
  btn.disabled = true;
  btn.textContent = 'Taranıyor...';
  try {
    const res = await chrome.runtime.sendMessage({ action: 'probe_media', url: ytUrl });
    if (res && res.ok && res.data) {
      if (res.data.title) $('ytTitle').textContent = res.data.title;
      state.probedStreams = Array.isArray(res.data.streams) ? res.data.streams : [];
      renderYouTubeControls(true);
    }
  } catch (_) {}
  btn.disabled = false;
  btn.textContent = 'Formatları Tara';
});

$('btnYtDownload').addEventListener('click', async () => {
  const btn = $('btnYtDownload');
  const ytUrl = normalizeYouTubeWatchUrl(state.targetUrl) || state.targetUrl;
  if (!ytUrl) return;
  const type = $('ytFormatSelect').value || 'Video';
  const quality = $('ytQualitySelect').value || 'best';
  const jobs = normalizeJobs($('jobsSelect').value);
  btn.disabled = true;
  try {
    await chrome.runtime.sendMessage({
      action: 'start_download',
      tabId: state.targetTabId,
      url: ytUrl,
      type,
      quality,
      jobs,
      title: $('ytTitle').textContent || state.targetTitle || '',
      sourceKind: 'youtube'
    });
    await loadJobs();
  } catch (_) {}
  setTimeout(() => { btn.disabled = false; }, 250);
});

/* ------------------------------------------------------- General Media UI */

function compatibleTargetsForItem(item) {
  const kind = String(item.kind || 'video').toLowerCase();
  const container = String(item.container || '').toLowerCase();

  if (kind === 'subtitle') {
    return [
      { value: 'SUBTITLE|original', label: 'Altyazı (SUBTITLE)' },
      { value: 'Original|original', label: 'Orijinal' }
    ];
  }

  const options = [{ value: 'Original|original', label: 'Orijinal' }];

  if (kind === 'hls' || kind === 'dash') {
    options.push({ value: 'MP4|best', label: 'MP4' });
  } else if (kind === 'video') {
    if (container === 'webm') {
      options.push({ value: 'WEBM|best', label: 'WEBM' });
    } else if (container === 'mp4' || container === 'm4v' || !container) {
      options.push({ value: 'MP4|best', label: 'MP4' });
    }
  }

  if (kind === 'video' || kind === 'audio' || kind === 'hls' || kind === 'dash') {
    options.push(
      { value: 'MP3|320kbps', label: 'MP3 320k' },
      { value: 'MP3|192kbps', label: 'MP3 192k' },
      { value: 'M4A|original', label: 'M4A' },
      { value: 'WAV|original', label: 'WAV' }
    );
    if (kind === 'audio' && (container === 'opus' || container === 'webm')) {
      options.push({ value: 'OPUS|original', label: 'OPUS' });
    }
  }

  return options;
}

function badgeMeta(item) {
  if (item.drm) return { text: 'DRM', cls: 'drm' };
  const kind = String(item.kind || 'video').toLowerCase();
  const cont = String(item.container || '').toUpperCase();
  if (kind === 'hls') return { text: 'HLS', cls: '' };
  if (kind === 'dash') return { text: 'DASH', cls: '' };
  if (kind === 'subtitle') return { text: cont || 'SUB', cls: 'subtitle' };
  if (kind === 'audio') return { text: cont || 'SES', cls: 'audio' };
  return { text: cont || 'MP4', cls: '' };
}

function renderGeneralMedia() {
  const listEl = $('tabMediaList');
  const drmBanner = $('drmBanner');
  drmBanner.hidden = !state.drmDetected;

  $('generalPageTitle').textContent = state.targetTitle || state.targetUrl || 'Sayfadaki medya akışları';
  listEl.textContent = '';

  if (!state.tabMedia.length) {
    const empty = document.createElement('div');
    empty.className = 'empty-state';
    empty.textContent = state.drmDetected
      ? 'DRM korumalı oynatma algılandı; indirilebilir açık akış bulunamadı.'
      : 'Bu sekmede henüz medya akışı yakalanmadı.';
    listEl.appendChild(empty);
    return;
  }

  for (const item of state.tabMedia) {
    const row = document.createElement('div');
    const isDrmBlocked = Boolean(item.drm || (state.drmDetected && item.kind !== 'subtitle'));
    row.className = 'media-item' + (isDrmBlocked ? ' drm-blocked' : '');
    row.setAttribute('data-testid', 'media-item');

    const top = document.createElement('div');
    top.className = 'media-item-top';

    const badgeInfo = badgeMeta(Object.assign({}, item, { drm: isDrmBlocked }));
    const badge = document.createElement('span');
    badge.className = 'kind-badge ' + badgeInfo.cls;
    badge.textContent = badgeInfo.text;

    const name = document.createElement('span');
    name.className = 'media-name';
    name.textContent = item.filename || item.title || item.url;
    name.title = item.url;

    top.append(badge, name);

    const sub = document.createElement('div');
    sub.className = 'media-sub';
    const metaParts = [];
    if (item.size > 0) metaParts.push(formatBytes(item.size));
    if (item.mime) metaParts.push(item.mime);
    if (item.isSegment && item.segmentCount > 1) metaParts.push(`${item.segmentCount} parça`);
    if (!metaParts.length) metaParts.push(item.url);
    sub.textContent = metaParts.join(' · ');
    sub.title = item.url;

    const actions = document.createElement('div');
    actions.className = 'media-item-actions';

    const sel = document.createElement('select');
    sel.setAttribute('data-testid', 'media-format-select');
    const targets = compatibleTargetsForItem(item);
    for (const opt of targets) {
      const o = document.createElement('option');
      o.value = opt.value;
      o.textContent = opt.label;
      sel.appendChild(o);
    }
    sel.disabled = isDrmBlocked;

    const dlBtn = document.createElement('button');
    dlBtn.type = 'button';
    dlBtn.className = 'btn btn-primary btn-mini';
    dlBtn.setAttribute('data-testid', 'media-download-btn');
    dlBtn.textContent = isDrmBlocked ? 'DRM Engelli' : 'İndir';
    dlBtn.disabled = isDrmBlocked;

    dlBtn.addEventListener('click', async () => {
      if (isDrmBlocked) return;
      const [type, quality] = (sel.value || 'Original|original').split('|');
      const jobs = normalizeJobs($('jobsSelect').value);
      dlBtn.disabled = true;
      try {
        await chrome.runtime.sendMessage({
          action: 'start_download',
          tabId: state.targetTabId,
          url: item.url,
          type: type || 'Original',
          quality: quality || 'original',
          jobs,
          title: item.title || state.targetTitle || '',
          suggestedFilename: item.filename || '',
          referer: item.referer || state.targetUrl || '',
          origin: item.origin || '',
          sourceKind: (item.kind === 'hls' || item.kind === 'dash') ? item.kind : 'media'
        });
        await loadJobs();
      } catch (_) {}
      setTimeout(() => { dlBtn.disabled = isDrmBlocked; }, 250);
    });

    actions.append(sel, dlBtn);
    row.append(top, sub, actions);
    listEl.appendChild(row);
  }
}

async function refreshActiveTabMedia(scanDom = false) {
  const tab = await resolveTargetTab();
  state.targetTabId = tab && typeof tab.id === 'number' ? tab.id : null;
  state.targetUrl = (tab && tab.url) || '';
  state.targetTitle = (tab && tab.title) || '';

  const res = await chrome.runtime.sendMessage({
    action: 'get_tab_media',
    tabId: state.targetTabId,
    scanDom
  }).catch(() => null);

  if (res && res.ok) {
    state.isYouTube = Boolean(res.isYouTube);
    state.targetUrl = res.url || state.targetUrl;
    state.targetTitle = res.title || state.targetTitle;
    state.drmDetected = Boolean(res.drmDetected);
    state.tabMedia = Array.isArray(res.media) ? res.media : [];
  } else {
    state.isYouTube = Boolean(normalizeYouTubeWatchUrl(state.targetUrl));
    state.drmDetected = false;
    state.tabMedia = [];
  }

  const badge = $('tabSourceBadge');
  if (state.isYouTube) {
    badge.textContent = 'YOUTUBE';
    badge.className = 'tab-pill yt';
    $('youtubePanel').hidden = false;
    $('generalPanel').hidden = true;
    const cleanTitle = String(state.targetTitle || 'YouTube Video')
      .replace(/^\(\d+\)\s+/, '')
      .replace(/\s+[-–|]\s*YouTube$/i, '')
      .trim();
    $('ytTitle').textContent = cleanTitle || state.targetUrl;
    renderYouTubeControls(false);
  } else {
    badge.textContent = 'WEB';
    badge.className = 'tab-pill';
    $('youtubePanel').hidden = true;
    $('generalPanel').hidden = false;
    renderGeneralMedia();
  }
}

$('btnScanDom').addEventListener('click', async () => {
  const btn = $('btnScanDom');
  btn.disabled = true;
  btn.textContent = 'Taranıyor...';
  await refreshActiveTabMedia(true);
  btn.disabled = false;
  btn.textContent = 'Sayfayı Tara';
});

$('btnClearMedia').addEventListener('click', async () => {
  if (state.targetTabId !== null && state.targetTabId >= 0) {
    await chrome.runtime.sendMessage({ action: 'clear_tab_media', tabId: state.targetTabId }).catch(() => {});
  }
  state.tabMedia = [];
  state.drmDetected = false;
  renderGeneralMedia();
});

/* -------------------------------------------------------- Manual URL Drawer */

$('btnManualDownload').addEventListener('click', async () => {
  const input = $('manualUrlInput');
  const feedback = $('manualFeedback');
  const url = String(input.value || '').trim();
  const [type, quality] = ($('manualFormatSelect').value || 'Original|original').split('|');
  const jobs = normalizeJobs($('jobsSelect').value);

  feedback.hidden = true;
  if (!/^https?:\/\//i.test(url)) {
    feedback.textContent = 'Lütfen geçerli bir http:// veya https:// adresi girin.';
    feedback.hidden = false;
    return;
  }

  const btn = $('btnManualDownload');
  btn.disabled = true;
  try {
    const res = await chrome.runtime.sendMessage({
      action: 'start_download',
      tabId: state.targetTabId,
      url,
      type: type || 'Original',
      quality: quality || 'original',
      jobs
    });
    if (res && !res.ok && res.error) {
      feedback.textContent = res.error;
      feedback.hidden = false;
    } else {
      input.value = '';
      await loadJobs();
    }
  } catch (e) {
    feedback.textContent = (e && e.message) || 'İndirme başlatılamadı.';
    feedback.hidden = false;
  }
  setTimeout(() => { btn.disabled = false; }, 250);
});

/* ----------------------------------------------------------- Queue & Jobs */

function renderJobCard(job) {
  const card = document.createElement('div');
  card.className = 'job-card ' + (job.state || '');
  card.setAttribute('data-testid', 'job-card');

  const top = document.createElement('div');
  top.className = 'job-top';

  const label = document.createElement('span');
  label.className = 'job-label';
  label.textContent = job.label || job.type || 'RuviTube';

  const progress = document.createElement('span');
  progress.className = 'job-progress';
  progress.setAttribute('data-testid', 'job-progress');
  if (job.state === 'done') {
    progress.textContent = '100% · ' + TR.statusDone;
  } else if (job.state === 'failed') {
    progress.textContent = job.status || TR.statusError;
  } else {
    const pct = Math.max(0, Math.min(100, Math.round(Number(job.percent) || 0)));
    progress.textContent = job.speed ? `${pct}% · ${job.speed}` : `${pct}%`;
  }

  top.append(label, progress);

  const sub = document.createElement('div');
  sub.className = 'job-sub';

  const statusText = document.createElement('span');
  statusText.className = 'job-status-text';
  if (job.state === 'done') {
    statusText.textContent = job.fileName || job.status || TR.statusDone;
  } else if (job.state === 'failed') {
    statusText.textContent = job.error || job.status || TR.statusError;
  } else {
    statusText.textContent = job.status || 'Hazırlanıyor...';
  }

  const btns = document.createElement('div');
  btns.className = 'job-btns';

  if (job.state === 'running' || job.state === 'downloading' || job.state === 'queued') {
    const cancelBtn = document.createElement('button');
    cancelBtn.type = 'button';
    cancelBtn.className = 'btn btn-ghost btn-mini';
    cancelBtn.setAttribute('data-testid', 'job-cancel');
    cancelBtn.textContent = 'İptal';
    cancelBtn.addEventListener('click', async () => {
      cancelBtn.disabled = true;
      await chrome.runtime.sendMessage({ action: 'cancel_job', jobId: job.jobId }).catch(() => {});
      await loadJobs();
    });
    btns.appendChild(cancelBtn);
  } else if (job.state === 'failed') {
    const retryBtn = document.createElement('button');
    retryBtn.type = 'button';
    retryBtn.className = 'btn btn-ghost btn-mini';
    retryBtn.setAttribute('data-testid', 'job-retry');
    retryBtn.textContent = 'Tekrar Dene';
    retryBtn.addEventListener('click', async () => {
      retryBtn.disabled = true;
      await chrome.runtime.sendMessage({ action: 'retry_job', jobId: job.jobId }).catch(() => {});
      await loadJobs();
    });
    btns.appendChild(retryBtn);
  } else if (job.state === 'done' && job.filePath) {
    const openBtn = document.createElement('button');
    openBtn.type = 'button';
    openBtn.className = 'btn btn-ghost btn-mini';
    openBtn.setAttribute('data-testid', 'job-open');
    openBtn.textContent = 'Aç';
    openBtn.addEventListener('click', () => {
      chrome.runtime.sendMessage({ action: 'open_file', filePath: job.filePath }).catch(() => {});
    });
    btns.appendChild(openBtn);
  }

  sub.append(statusText, btns);

  const track = document.createElement('div');
  track.className = 'progress-track';
  const fill = document.createElement('span');
  fill.className = 'progress-fill';
  const pct = job.state === 'done' ? 100 : Math.max(0, Math.min(100, Number(job.percent) || 0));
  fill.style.width = pct + '%';
  track.appendChild(fill);

  card.append(top, sub, track);
  card.title = job.error || job.status || '';
  return card;
}

function renderJobsList(jobs) {
  const container = $('jobs');
  const activeCount = jobs.filter(j => j.state === 'running' || j.state === 'downloading' || j.state === 'queued').length;
  $('queueSummary').textContent = `${activeCount} aktif · ${jobs.length} toplam`;

  const visible = jobs.slice(0, 10);
  container.textContent = '';
  if (!visible.length) {
    const empty = document.createElement('div');
    empty.className = 'empty-state';
    empty.textContent = TR.popupIdle;
    container.appendChild(empty);
    return;
  }
  visible.forEach(job => container.appendChild(renderJobCard(job)));
}

async function loadJobs() {
  try {
    const response = await chrome.runtime.sendMessage({ action: 'get_jobs' });
    if (response && response.ok) {
      renderJobsList(response.jobs || []);
    }
  } catch (_) {}
}

/* ---------------------------------------------------- Settings & Utilities */

async function loadJobsSetting() {
  try {
    const stored = await chrome.storage.local.get(SETTINGS_KEY);
    const s = (stored && stored[SETTINGS_KEY]) || {};
    const j = normalizeJobs(s.jobs !== undefined ? s.jobs : s.jobsCount);
    $('jobsSelect').value = String(VALID_JOBS.includes(j) ? j : 4);
  } catch (_) {
    $('jobsSelect').value = '4';
  }
}

$('jobsSelect').addEventListener('change', async () => {
  const jobs = normalizeJobs($('jobsSelect').value);
  try {
    const stored = await chrome.storage.local.get(SETTINGS_KEY);
    const current = (stored && stored[SETTINGS_KEY]) || {};
    await chrome.storage.local.set({ [SETTINGS_KEY]: Object.assign({}, current, { jobs }) });
  } catch (_) {}
});

chrome.storage.onChanged.addListener((changes, area) => {
  if (area === 'local' && changes[SETTINGS_KEY]) {
    const s = changes[SETTINGS_KEY].newValue || {};
    const j = normalizeJobs(s.jobs !== undefined ? s.jobs : s.jobsCount);
    $('jobsSelect').value = String(VALID_JOBS.includes(j) ? j : 4);
  }
  if (area === 'session' && changes[JOBS_KEY]) {
    const rawMap = changes[JOBS_KEY].newValue || {};
    const list = Object.values(rawMap).sort((a, b) => (b.createdAt || 0) - (a.createdAt || 0));
    renderJobsList(list);
  }
  if (area === 'session' && changes['ruvitube.logs']) {
    renderLogsList(changes['ruvitube.logs'].newValue || []);
  }
});

function renderLogsList(logs) {
  const box = $('logList');
  const badge = $('logCount');
  if (!box) return;
  const items = Array.isArray(logs) ? logs : [];
  if (badge) badge.textContent = items.length + ' kayıt';
  box.textContent = '';
  if (!items.length) {
    const empty = document.createElement('div');
    empty.className = 'empty-state';
    empty.textContent = 'Henüz arka plan kaydı yok.';
    box.appendChild(empty);
    return;
  }
  for (let i = items.length - 1; i >= 0; i--) {
    const entry = items[i];
    const row = document.createElement('div');
    row.className = 'log-row ' + (entry.level || 'info');
    const ts = document.createElement('span');
    ts.className = 'log-ts';
    ts.textContent = entry.time || '';
    const src = document.createElement('span');
    src.className = 'log-src';
    src.textContent = entry.source || 'bg';
    const txt = document.createElement('span');
    txt.className = 'log-txt';
    txt.textContent = entry.text || '';
    row.append(ts, src, txt);
    box.appendChild(row);
  }
}

async function loadLogs() {
  try {
    const res = await chrome.runtime.sendMessage({ action: 'get_logs' });
    if (res && res.ok) renderLogsList(res.logs);
  } catch (_) {}
}

const clearLogsBtn = $('btnClearLogs');
if (clearLogsBtn) {
  clearLogsBtn.addEventListener('click', e => {
    e.preventDefault();
    e.stopPropagation();
    chrome.runtime.sendMessage({ action: 'clear_logs' }).then(() => renderLogsList([])).catch(() => {});
  });
}

$('options').addEventListener('click', () => {
  chrome.runtime.openOptionsPage();
  window.close();
});

$('openFolder').addEventListener('click', () => {
  chrome.runtime.sendMessage({ action: 'open_folder' }).catch(() => {});
});

/* --------------------------------------------------------------- Bootstrap */

applyI18n();
checkHostStatus();
initUpdateBanner();
loadJobsSetting();
refreshActiveTabMedia(false);
loadJobs();
loadLogs();
setInterval(loadJobs, 600);
