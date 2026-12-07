/* RuviTube — ayarlar sayfası. Tek doğruluk kaynağı chrome.storage.local: 'ruvitube.settings'. */
'use strict';

const TR = {
  optTitle: 'RuviTube ayarları',
  extName: 'RuviTube',
  optDefaults: 'Varsayılanlar',
  optVideoQuality: 'Varsayılan görüntü kalitesi',
  optAudioQuality: 'Varsayılan MP3 ses kalitesi',
  optClipLength: 'Varsayılan kesit süresi (saniye)',
  optJobs: 'Paralel Range Parçaları (--jobs)',
  optJobsHint: 'Aynı anda indirilecek HTTP Range parça sayısı',
  optAfterDownload: 'İndirme sonrası',
  optOpenDownloads: 'Chrome İndirilenler sayfasını aç',
  optOpenFile: 'İndirilen dosyayı aç',
  optOpenFolder: 'İndirme klasörünü aç',
  optBehavior: 'Davranış',
  optFloatingPill: 'Video oynatıcı üzerinde kalite & MP3 menüsü',
  optShowStatus: 'Düğme üzerinde yüzde göster',
  optRememberClip: 'Son kullanılan kesit süresini hatırla',
  optSaved: 'Kaydedildi',
  optReset: 'Varsayılana dön'
};

const SETTINGS_KEY = 'ruvitube.settings';
const DEFAULTS = {
  openDownloads: false,
  openFile: false,
  openFolder: false,
  videoQuality: '1080p',
  audioQuality: '320kbps',
  clipLength: 30,
  jobs: 4,
  rememberClip: true,
  showStatus: true,
  showFloatingPill: false
};

const VALID_JOBS = [1, 2, 4, 8, 16];
function normalizeJobs(raw) {
  const n = Math.round(Number(raw));
  if (!Number.isFinite(n)) return DEFAULTS.jobs;
  if (VALID_JOBS.includes(n)) return n;
  return Math.min(16, Math.max(1, n));
}

const CHECKS = ['openDownloads', 'openFile', 'openFolder', 'rememberClip', 'showStatus', 'showFloatingPill'];
const SELECTS = ['videoQuality', 'audioQuality'];
const $ = id => document.getElementById(id);

function applyI18n() {
  document.querySelectorAll('[data-i18n]').forEach(node => {
    const message = TR[node.dataset.i18n];
    if (message) node.textContent = message;
  });
  document.documentElement.lang = 'tr';
  $('version').textContent = chrome.runtime.getManifest().version;
}

function readForm() {
  const value = {};
  CHECKS.forEach(id => { value[id] = $(id).checked; });
  SELECTS.forEach(id => { value[id] = $(id).value; });
  value.jobs = normalizeJobs($('jobs').value);
  const clip = Number($('clipLength').value);
  value.clipLength = Number.isFinite(clip) ? Math.max(1, Math.round(clip)) : DEFAULTS.clipLength;
  return value;
}

function render(settings) {
  CHECKS.forEach(id => { $(id).checked = !!settings[id]; });
  SELECTS.forEach(id => {
    const el = $(id);
    const val = settings[id];
    const hasOption = Array.from(el.options).some(o => o.value === val);
    el.value = hasOption ? val : DEFAULTS[id];
  });
  const normalizedJobs = normalizeJobs(settings.jobs);
  $('jobs').value = String(VALID_JOBS.includes(normalizedJobs) ? normalizedJobs : DEFAULTS.jobs);
  $('clipLength').value = String(settings.clipLength);
}

let saveTimer = 0;
function scheduleSave() {
  clearTimeout(saveTimer);
  saveTimer = setTimeout(async () => {
    const settings = readForm();
    await chrome.storage.local.set({ [SETTINGS_KEY]: settings });
    render(settings);
    const badge = $('saved');
    badge.classList.add('show');
    setTimeout(() => badge.classList.remove('show'), 1200);
  }, 180);
}

async function load() {
  const stored = await chrome.storage.local.get(SETTINGS_KEY);
  const raw = (stored && stored[SETTINGS_KEY]) || {};
  const merged = Object.assign({}, DEFAULTS, raw);
  if (raw.jobs === undefined && raw.jobsCount !== undefined) {
    merged.jobs = normalizeJobs(raw.jobsCount);
  }
  render(merged);
}

async function checkHostStatus() {
  const banner = $('setupBanner');
  const statusEl = $('setupStatus');
  if (!banner) return;
  try {
    const res = await chrome.runtime.sendMessage({ action: 'check_native_host' });
    const ok = Boolean(res && res.ok);
    banner.hidden = ok;
    if (!ok && statusEl) {
      statusEl.textContent = (res && res.error) ? res.error : '';
    }
  } catch (_) {
    banner.hidden = false;
  }
}

if ($('btnInstallHost')) {
  $('btnInstallHost').addEventListener('click', async () => {
    const btn = $('btnInstallHost');
    const statusEl = $('setupStatus');
    btn.disabled = true;
    try {
      const res = await chrome.runtime.sendMessage({ action: 'download_all_in_one' });
      if (res && res.ok) {
        btn.textContent = '✓ İndirildi — dosyayı açın';
        if (statusEl) statusEl.textContent = 'İndirilenler klasöründen RuviTube-AllInOne.cmd dosyasını çalıştırıp ardından Yenile butonuna basın.';
      } else {
        btn.textContent = 'Hata — tekrar deneyin';
        if (statusEl && res && res.error) statusEl.textContent = res.error;
      }
    } catch (_) {
      btn.textContent = 'Hata — tekrar deneyin';
    }
    setTimeout(() => {
      btn.disabled = false;
      btn.textContent = '⬇ All-in-One Kurulumu İndir';
    }, 4000);
  });
}

if ($('btnRecheckHost')) {
  $('btnRecheckHost').addEventListener('click', () => {
    const statusEl = $('setupStatus');
    if (statusEl) statusEl.textContent = 'Kontrol ediliyor...';
    checkHostStatus();
  });
}

applyI18n();
load();
checkHostStatus();

CHECKS.concat(SELECTS, ['jobs', 'clipLength']).forEach(id => {
  $(id).addEventListener('change', scheduleSave);
});

$('reset').addEventListener('click', async () => {
  await chrome.storage.local.set({ [SETTINGS_KEY]: Object.assign({}, DEFAULTS) });
  render(DEFAULTS);
});

const JOB_LOGS_KEY = 'ruvitube.jobLogs';
let cachedJobLogs = [];
let selectedJobId = null;

function formatDuration(ms) {
  if (typeof ms !== 'number' || !Number.isFinite(ms)) return '';
  if (ms < 1000) return ms + ' ms';
  return (ms / 1000).toFixed(1) + ' sn';
}

function renderJobLogDetail(rec) {
  const detail = $('jobLogDetail');
  if (!detail) return;
  detail.textContent = '';
  if (!rec) {
    const empty = document.createElement('div');
    empty.className = 'log-empty';
    empty.textContent = 'Detaylarını görmek için soldan bir dosya seçin.';
    detail.appendChild(empty);
    return;
  }
  const head = document.createElement('div');
  head.className = 'job-detail-head';
  const strong = document.createElement('strong');
  strong.textContent = rec.fileName || rec.title || 'İndirme';
  const meta = document.createElement('span');
  const dur = formatDuration(rec.durationMs);
  meta.textContent = `${rec.type || 'Video'} · ${rec.quality || 'best'}${dur ? ' · ' + dur : ''} · ${rec.url || ''}`;
  head.append(strong, meta);

  const entriesBox = document.createElement('div');
  entriesBox.className = 'job-detail-entries';
  const entries = Array.isArray(rec.entries) ? rec.entries : [];
  if (!entries.length) {
    const empty = document.createElement('div');
    empty.className = 'log-empty';
    empty.textContent = 'Bu iş için henüz günlük satırı yok.';
    entriesBox.appendChild(empty);
  } else {
    for (const e of entries) {
      const row = document.createElement('div');
      row.className = 'log-entry ' + (e.level || 'info');
      const tm = document.createElement('span');
      tm.className = 'log-entry-time';
      tm.textContent = e.time || '';
      const st = document.createElement('span');
      st.className = 'log-entry-stage';
      st.textContent = e.stage ? `[${e.stage}]` : '[log]';
      const tx = document.createElement('span');
      tx.className = 'log-entry-text';
      tx.textContent = e.text || '';
      row.append(tm, st, tx);
      entriesBox.appendChild(row);
    }
  }
  detail.append(head, entriesBox);
}

function renderJobLogs(list) {
  const box = $('jobHistoryList');
  if (!box) return;
  cachedJobLogs = Array.isArray(list) ? list.slice(0, 10) : [];
  box.textContent = '';
  if (!cachedJobLogs.length) {
    selectedJobId = null;
    const empty = document.createElement('div');
    empty.className = 'log-empty';
    empty.textContent = 'Henüz indirme kaydı yok.';
    box.appendChild(empty);
    renderJobLogDetail(null);
    return;
  }
  if (!selectedJobId || !cachedJobLogs.some(x => x.jobId === selectedJobId)) {
    selectedJobId = cachedJobLogs[0].jobId;
  }
  cachedJobLogs.forEach((rec, idx) => {
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'job-history-item' + (rec.jobId === selectedJobId ? ' active' : '');
    const title = document.createElement('div');
    title.className = 'job-history-title';
    title.textContent = `${idx + 1}. ${rec.fileName || rec.title || rec.url || 'Dosya'}`;

    const meta = document.createElement('div');
    meta.className = 'job-history-meta';
    const fmt = document.createElement('span');
    fmt.className = 'badge';
    fmt.textContent = rec.type || 'Video';

    const status = document.createElement('span');
    if (rec.state === 'done' && rec.ok !== false) {
      status.className = 'badge ok';
      status.textContent = 'Tamamlandı';
    } else if (rec.state === 'failed' || rec.ok === false) {
      status.className = 'badge err';
      status.textContent = 'Hata';
    } else {
      status.className = 'badge run';
      status.textContent = 'Sürüyor';
    }
    meta.append(fmt, status);
    const dur = formatDuration(rec.durationMs);
    if (dur) {
      const dSpan = document.createElement('span');
      dSpan.textContent = dur;
      meta.appendChild(dSpan);
    }
    btn.append(title, meta);
    btn.addEventListener('click', () => {
      selectedJobId = rec.jobId;
      renderJobLogs(cachedJobLogs);
    });
    box.appendChild(btn);
  });
  const activeRec = cachedJobLogs.find(x => x.jobId === selectedJobId) || cachedJobLogs[0];
  renderJobLogDetail(activeRec);
}

async function loadJobLogs() {
  try {
    const res = await chrome.runtime.sendMessage({ action: 'get_job_logs' });
    if (res && res.ok) renderJobLogs(res.logs);
  } catch (_) {}
}

if ($('btnClearJobLogs')) {
  $('btnClearJobLogs').addEventListener('click', () => {
    chrome.runtime.sendMessage({ action: 'clear_job_logs' }).then(() => renderJobLogs([])).catch(() => {});
  });
}

if ($('btnCopyJobLog')) {
  $('btnCopyJobLog').addEventListener('click', () => {
    const rec = cachedJobLogs.find(x => x.jobId === selectedJobId);
    if (!rec) return;
    const lines = [
      `Dosya: ${rec.fileName || rec.title || ''}`,
      `Format: ${rec.type || ''} (${rec.quality || ''})`,
      `URL: ${rec.url || ''}`,
      `Durum: ${rec.state || ''} ${rec.error || ''}`,
      '---'
    ].concat((rec.entries || []).map(e => `${e.time || ''} [${e.stage || 'log'}] ${e.text || ''}`));
    navigator.clipboard.writeText(lines.join('\n')).catch(() => {});
  });
}

chrome.storage.onChanged.addListener((changes, area) => {
  if (area === 'local' && changes[JOB_LOGS_KEY]) {
    renderJobLogs(changes[JOB_LOGS_KEY].newValue || []);
  }
});

loadJobLogs();
