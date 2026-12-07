/*
 * RuviTube — MV3 Service Worker (v2.8.0).
 *
 * Manages per-tab media sniffing (webRequest + MAIN/DOM hints),
 * Native Messaging ports (com.ruvitube.nativehost), deterministic download queue,
 * format/quality normalization, and guarded update checks.
 */
'use strict';

const HOST = 'com.ruvitube.nativehost';
const ALL_IN_ONE_URL = 'https://raw.githubusercontent.com/mtahiryilmazz/RuviTools/main/ruvitube/installer/RuviTube-AllInOne.cmd';
const JOBS_KEY = 'ruvitube.jobs';
const JOB_LOGS_KEY = 'ruvitube.jobLogs';
const MAX_JOB_LOGS = 10;
const MAX_ENTRIES_PER_JOB = 200;
const SETTINGS_KEY = 'ruvitube.settings';
const TAB_MEDIA_KEY = 'ruvitube.tabMedia';
const DISABLE_UPDATE_KEY = 'ruvitube.disableUpdateCheck';

const MAX_ACTIVE = 2;
const JOB_TTL_MS = 6 * 60 * 60 * 1000;
const MAX_TABS = 30;
const MAX_ITEMS_PER_TAB = 40;
const MAX_HEADERS = 500;
const HEADER_TTL_MS = 30 * 60 * 1000;

chrome.storage.session.set({ 'ruvitube.bgVersion': 'sw-2.8.0-ruvi' }).catch(() => {});

const VIDEO_QUALITIES = [
  'best', 'h264', 'mp4-h264', '4320p60', '4320p', '2160p60', '2160p',
  '1440p60', '1440p', '1080p60', '1080p', '720p60', '720p', '480p', '360p', '240p', '144p'
];
const AUDIO_QUALITIES = ['320kbps', '256kbps', '192kbps', '128kbps', 'vbr', 'original'];
const MEDIA_TYPES = ['Video', 'MP4', 'WEBM', 'MP3', 'M4A', 'OPUS', 'WAV', 'AAC', 'Original', 'SUBTITLE'];

let jobsCache = null;
let jobLogsCache = null;
let jobLogLock = Promise.resolve();

function formatLogTime(ts) {
  const d = new Date(ts);
  const p = n => (n < 10 ? '0' : '') + n;
  return p(d.getHours()) + ':' + p(d.getMinutes()) + ':' + p(d.getSeconds());
}

function withJobLogLock(fn) {
  const run = jobLogLock.then(fn, fn);
  jobLogLock = run.then(() => undefined, () => undefined);
  return run;
}

async function getJobLogs() {
  if (jobLogsCache) return jobLogsCache;
  try {
    const stored = await chrome.storage.local.get(JOB_LOGS_KEY);
    jobLogsCache = Array.isArray(stored && stored[JOB_LOGS_KEY]) ? stored[JOB_LOGS_KEY] : [];
  } catch (_) {
    jobLogsCache = [];
  }
  return jobLogsCache;
}

async function persistJobLogs(list) {
  jobLogsCache = list.slice(0, MAX_JOB_LOGS);
  await chrome.storage.local.set({ [JOB_LOGS_KEY]: jobLogsCache }).catch(() => {});
}

function upsertJobLogEntry(job, patch = {}, logLine = null) {
  if (!job || !job.jobId) return Promise.resolve();
  return withJobLogLock(async () => {
    const list = await getJobLogs();
    const idx = list.findIndex(item => item.jobId === job.jobId);
    const now = Date.now();
    let rec = idx >= 0 ? list[idx] : {
      jobId: job.jobId,
      title: job.title || job.label || job.url || 'İndirme',
      fileName: job.fileName || '',
      type: job.type || 'Video',
      quality: job.quality || 'best',
      url: job.url || '',
      state: job.state || 'running',
      ok: job.ok !== false,
      error: job.error || '',
      startedAt: job.createdAt || now,
      finishedAt: null,
      durationMs: null,
      entries: [],
      _lastSig: ''
    };
    Object.assign(rec, patch);
    if (logLine && logLine.text) {
      const msg = String(logLine.text).trim().slice(0, 360);
      const stage = String(logLine.stage || '').trim();
      const level = logLine.level || 'info';
      const sig = level + '|' + stage + '|' + msg;
      if (msg && sig !== rec._lastSig) {
        rec._lastSig = sig;
        rec.entries.push({ time: formatLogTime(now), level, stage, text: msg });
        if (rec.entries.length > MAX_ENTRIES_PER_JOB) {
          rec.entries.splice(0, rec.entries.length - MAX_ENTRIES_PER_JOB);
        }
      }
    }
    if (idx >= 0) list.splice(idx, 1);
    list.unshift(rec);
    await persistJobLogs(list);
  });
}
let tabMediaCache = null;
let lock = Promise.resolve();
let mediaLock = Promise.resolve();
const nativePorts = new Map();
const headerCache = new Map();
const downloadIndex = new Map();
const ytDirectStreams = new Map();
const pendingRpc = new Map();
let sharedHostPort = null;
let hasPendingUpdate = false;
const YT_DIRECT_TTL_MS = 15 * 60 * 1000;

async function getCookieHeaderForUrl(url) {
  if (!chrome.cookies || typeof chrome.cookies.getAll !== 'function') return '';
  if (typeof url !== 'string' || !/^https?:\/\//i.test(url)) return '';
  try {
    const list = await chrome.cookies.getAll({ url });
    if (!Array.isArray(list) || list.length === 0) return '';
    let out = '';
    for (const c of list) {
      if (!c || !c.name) continue;
      const part = `${c.name}=${c.value || ''}`;
      const next = out ? `${out}; ${part}` : part;
      if (next.length > 16384) break;
      out = next;
    }
    return out;
  } catch (_) {
    return '';
  }
}

function recordYtDirectStream(tabId, rawUrl) {
  if (tabId < 0 || typeof rawUrl !== 'string') return;
  let parsed;
  try {
    parsed = new URL(rawUrl);
  } catch (_) {
    return;
  }
  const host = parsed.hostname.toLowerCase();
  if (!(host === 'googlevideo.com' || host.endsWith('.googlevideo.com'))) return;
  if (parsed.pathname !== '/videoplayback') return;
  const mime = (parsed.searchParams.get('mime') || '').toLowerCase();
  parsed.searchParams.delete('range');
  parsed.searchParams.delete('rn');
  parsed.searchParams.delete('rbuf');
  const cleanUrl = parsed.toString();
  const entry = ytDirectStreams.get(tabId) || { videoUrl: '', audioUrl: '', updatedAt: 0 };
  if (mime.startsWith('audio/')) entry.audioUrl = cleanUrl;
  else if (mime.startsWith('video/')) entry.videoUrl = cleanUrl;
  else return;
  entry.updatedAt = Date.now();
  ytDirectStreams.set(tabId, entry);
}

function withLock(fn) {
  const run = lock.then(fn, fn);
  lock = run.then(() => undefined, () => undefined);
  return run;
}

function withMediaLock(fn) {
  const run = mediaLock.then(fn, fn);
  mediaLock = run.then(() => undefined, () => undefined);
  return run;
}

async function getJobs() {
  if (jobsCache) return jobsCache;
  const stored = await chrome.storage.session.get(JOBS_KEY);
  jobsCache = (stored && stored[JOBS_KEY]) || {};
  return jobsCache;
}

async function persist(jobs) {
  jobsCache = jobs;
  const now = Date.now();
  for (const [id, job] of Object.entries(jobs)) {
    if (job.updatedAt && now - job.updatedAt > JOB_TTL_MS) delete jobs[id];
  }
  await chrome.storage.session.set({ [JOBS_KEY]: jobs });
}

async function getTabMediaMap() {
  if (tabMediaCache) return tabMediaCache;
  const stored = await chrome.storage.session.get(TAB_MEDIA_KEY);
  tabMediaCache = (stored && stored[TAB_MEDIA_KEY]) || {};
  return tabMediaCache;
}

async function persistTabMedia(map) {
  tabMediaCache = map;
  const keys = Object.keys(map);
  if (keys.length > MAX_TABS) {
    keys
      .sort((a, b) => (map[a]?.updatedAt || 0) - (map[b]?.updatedAt || 0))
      .slice(0, keys.length - MAX_TABS)
      .forEach(k => delete map[k]);
  }
  await chrome.storage.session.set({ [TAB_MEDIA_KEY]: map }).catch(() => {});
}

const DEFAULT_JOBS = 4;
const MIN_JOBS = 1;
const MAX_JOBS = 16;

function normalizeJobs(raw) {
  if (raw === undefined || raw === null || raw === '') return DEFAULT_JOBS;
  const n = Math.round(Number(raw));
  if (!Number.isFinite(n)) return DEFAULT_JOBS;
  return Math.min(MAX_JOBS, Math.max(MIN_JOBS, n));
}

async function getSettings() {
  const stored = await chrome.storage.local.get(SETTINGS_KEY);
  const s = (stored && stored[SETTINGS_KEY]) || {};
  const merged = Object.assign({
    openDownloads: false,
    openFile: false,
    openFolder: false,
    videoQuality: '1080p',
    audioQuality: '320kbps',
    clipLength: 30,
    jobs: DEFAULT_JOBS,
    rememberClip: true,
    showStatus: true,
    showFloatingPill: false
  }, s);
  merged.jobs = normalizeJobs(s.jobs !== undefined ? s.jobs : s.jobsCount);
  return merged;
}

function sendToTab(tabId, message) {
  if (tabId === null || tabId === undefined || tabId < 0) return;
  chrome.tabs.sendMessage(tabId, message).catch(() => {});
}

function isFirefoxBrowser() {
  return (typeof browser !== 'undefined' && typeof browser.runtime?.getBrowserInfo === 'function')
    || (typeof navigator !== 'undefined' && typeof navigator.userAgent === 'string' && navigator.userAgent.includes('Firefox'));
}

function openDownloadsPage() {
  const url = isFirefoxBrowser() ? 'about:downloads' : 'chrome://downloads/';
  try {
    Promise.resolve(chrome.tabs.create({ url })).catch(() => {
      try { chrome.downloads.showDefaultFolder(); } catch (_) {}
    });
  } catch (_) {
    try { chrome.downloads.showDefaultFolder(); } catch (_) {}
  }
}

function isYoutubeUrl(url) {
  if (typeof url !== 'string' || url.length > 2048) return false;
  return /^https:\/\/(?:www\.|m\.|music\.)?youtube\.com\/(?:watch\?(?:[^#]*&)?v=[\w-]{6,20}|shorts\/[\w-]{6,20}|live\/[\w-]{6,20}|embed\/[\w-]{6,20})(?:[?&#].*)?$/.test(url)
    || /^https:\/\/youtu\.be\/[\w-]{6,20}(?:[?&#].*)?$/.test(url);
}

function isDownloadableUrl(url) {
  if (typeof url !== 'string' || !url.length || url.length > 8192) return false;
  if (/[\x00-\x20\x7f]/.test(url)) return false;
  try {
    const u = new URL(url);
    return u.protocol === 'http:' || u.protocol === 'https:';
  } catch (_) {
    return false;
  }
}

function sanitizeHttpHeaderUrl(raw) {
  if (typeof raw !== 'string') return '';
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > 4096 || /[\x00-\x1f\x7f]/.test(trimmed)) return '';
  try {
    const u = new URL(trimmed);
    return (u.protocol === 'http:' || u.protocol === 'https:') ? u.href : '';
  } catch (_) {
    return '';
  }
}

function isFiniteNumber(v) {
  return typeof v === 'number' && Number.isFinite(v);
}

function normalizeClip(clip) {
  if (clip === undefined || clip === null) return null;
  if (typeof clip !== 'object') return false;
  const start = Number(clip.startSec);
  const end = Number(clip.endSec);
  if (!isFiniteNumber(start) || !isFiniteNumber(end)) return false;
  if (start < 0 || end <= start) return false;
  const out = {
    startSec: Math.round(start * 1000) / 1000,
    endSec: Math.round(end * 1000) / 1000
  };
  if (typeof clip.chapterTitle === 'string' && clip.chapterTitle.trim()) {
    out.chapterTitle = clip.chapterTitle.trim().slice(0, 100);
  }
  return out;
}

function normalizeMediaType(raw) {
  const found = MEDIA_TYPES.find(t => t.toLowerCase() === String(raw || '').toLowerCase());
  return found || 'Video';
}

function normalizeQuality(type, quality) {
  const q = String(quality || '').trim();
  if (type === 'Video' || type === 'MP4' || type === 'WEBM') {
    if (/^itag-\d{1,6}(?:-[a-z0-9]{1,8})?(?:\|\d{3,4}p(?:60)?(?::(?:mp4|webm))?)?$/i.test(q)) {
      return q.toLowerCase();
    }
    return VIDEO_QUALITIES.includes(q.toLowerCase()) ? q.toLowerCase() : 'best';
  }
  if (type === 'MP3') {
    return AUDIO_QUALITIES.includes(q.toLowerCase()) ? q.toLowerCase() : '320kbps';
  }
  return 'original';
}

function stampShort(seconds) {
  const total = Math.floor(seconds);
  const pad = n => (n < 10 ? '0' : '') + n;
  return pad(Math.floor(total / 3600)) + '-' + pad(Math.floor((total % 3600) / 60)) + '-' + pad(total % 60);
}

function labelFor(type, quality, clip, title) {
  let base;
  if (type === 'MP3') {
    const q = quality === 'vbr' ? 'VBR' : quality.replace('kbps', 'k');
    base = 'MP3 ' + q;
  } else if (type === 'M4A' || type === 'OPUS' || type === 'WAV' || type === 'AAC' || type === 'Original' || type === 'SUBTITLE') {
    base = type === 'SUBTITLE' ? 'Altyazı' : type;
  } else {
    const q = quality === 'best' ? 'En iyi' : (quality.includes('|') ? quality.split('|')[1].split(':')[0] : quality);
    base = `${type} ${q}`;
  }
  if (title && !clip) {
    return `${base} · ${String(title).slice(0, 42)}`;
  }
  if (!clip) return base;
  const range = stampShort(clip.startSec) + '–' + stampShort(clip.endSec);
  if (clip.chapterTitle) {
    return clip.chapterTitle + ' · ' + base + ' (' + range + ')';
  }
  return base + ' ✂ ' + range;
}

function activeCount(jobs) {
  return Object.values(jobs).filter(j => j.state === 'running' || j.state === 'downloading').length;
}

async function syncBadge(jobsArg) {
  try {
    const jobs = jobsArg || await getJobs();
    const active = activeCount(jobs);
    if (active > 0) {
      await chrome.action.setBadgeText({ text: String(active) }).catch(() => {});
      await chrome.action.setBadgeBackgroundColor({ color: '#ff5714' }).catch(() => {});
      return;
    }
    if (hasPendingUpdate) {
      await chrome.action.setBadgeText({ text: 'UP' }).catch(() => {});
      await chrome.action.setBadgeBackgroundColor({ color: '#2563eb' }).catch(() => {});
      return;
    }
    const tabs = await chrome.tabs.query({ active: true, lastFocusedWindow: true }).catch(() => []);
    const activeTab = tabs && tabs[0];
    if (activeTab && activeTab.id >= 0) {
      const map = await getTabMediaMap();
      const entry = map[String(activeTab.id)];
      const count = entry && Array.isArray(entry.items) ? entry.items.length : 0;
      await chrome.action.setBadgeText({ text: count > 0 ? String(count) : '' }).catch(() => {});
      await chrome.action.setBadgeBackgroundColor({ color: '#1f6feb' }).catch(() => {});
      return;
    }
    await chrome.action.setBadgeText({ text: '' }).catch(() => {});
  } catch (_) {}
}

function publicJob(job) {
  return {
    jobId: job.jobId,
    label: job.label,
    type: job.type,
    quality: job.quality,
    jobs: normalizeJobs(job.jobs),
    clip: job.clip,
    state: job.state,
    percent: job.percent || 0,
    status: job.status || '',
    speed: job.speed || '',
    stage: job.stage || '',
    ok: job.ok,
    error: job.error || '',
    fileName: job.fileName || '',
    filePath: job.filePath || ''
  };
}

async function broadcast(job) {
  sendToTab(job.tabId, Object.assign({ action: 'download_progress' }, publicJob(job)));
  const jobs = await getJobs();
  await syncBadge(jobs);
}

async function patchJob(jobId, patch) {
  return withLock(async () => {
    const jobs = await getJobs();
    const job = jobs[jobId];
    if (!job) return null;
    Object.assign(job, patch, { updatedAt: Date.now() });
    await persist(jobs);
    return job;
  });
}

function disposePort(jobId) {
  nativePorts.delete(jobId);
}

async function finishJob(jobId, patch) {
  const job = await withLock(async () => {
    const jobs = await getJobs();
    const current = jobs[jobId];
    if (!current || current.state === 'done' || current.state === 'failed') return null;
    Object.assign(current, patch, {
      state: patch.ok === false ? 'failed' : 'done',
      updatedAt: Date.now()
    });
    await persist(jobs);
    return current;
  });
  if (!job) return;

  if (job.ok !== false && job.downloadId !== undefined) {
    try {
      const items = await chrome.downloads.search({ id: job.downloadId });
      if (items && items[0] && items[0].filename) {
        await patchJob(jobId, { filePath: items[0].filename });
        job.filePath = items[0].filename;
      }
    } catch (_) {}
  }

  disposePort(jobId);
  const finishedAt = Date.now();
  const durationMs = job.createdAt ? Math.max(0, finishedAt - job.createdAt) : null;
  upsertJobLogEntry(
    job,
    {
      state: job.state,
      ok: job.ok !== false,
      error: job.error || '',
      fileName: job.fileName || '',
      title: job.title || job.label || job.fileName || job.url,
      finishedAt,
      durationMs
    },
    {
      level: job.ok === false ? 'error' : 'ok',
      stage: job.ok === false ? 'error' : 'done',
      text: job.ok === false
        ? (job.error || job.status || 'İşlem başarısız.')
        : ('Tamamlandı: ' + (job.fileName || job.label || 'Dosya hazır'))
    }
  ).catch(() => {});
  await broadcast(job);
  await promoteQueued();
  if (job.ok !== false && job.filePath) await afterDownload(job);
  await installPendingUpdateWhenIdle();
}

async function afterDownload(job) {
  const settings = await getSettings();
  if (settings.openFile) {
    if (job.downloadId !== undefined) {
      try { await chrome.downloads.open(job.downloadId); } catch (_) {}
    } else if (job.filePath) {
      try { await shellNative('open_file', job.filePath); } catch (_) {}
    }
  }
  if (settings.openFolder) {
    if (job.downloadId !== undefined) {
      try { await chrome.downloads.show(job.downloadId); }
      catch (_) { try { chrome.downloads.showDefaultFolder(); } catch (_) {} }
    } else {
      try { await shellNative('open_folder', ''); } catch (_) {}
    }
  }
  if (settings.openDownloads) openDownloadsPage();
}

function promoteQueuedLocked(jobs) {
  const promoted = [];
  const preparing = chrome.i18n.getMessage('statusPreparing') || 'Hazırlanıyor...';
  while (activeCount(jobs) < MAX_ACTIVE) {
    const next = Object.values(jobs)
      .filter(j => j.state === 'queued')
      .sort((a, b) => a.createdAt - b.createdAt)[0];
    if (!next) break;
    next.state = 'running';
    next.status = preparing;
    next.updatedAt = Date.now();
    promoted.push(Object.assign({}, next));
  }
  return promoted;
}

async function promoteQueued() {
  const promoted = await withLock(async () => {
    const jobs = await getJobs();
    const list = promoteQueuedLocked(jobs);
    if (list.length > 0) {
      await persist(jobs);
    }
    return list;
  });
  if (promoted.length > 0) {
    await syncBadge();
    for (const job of promoted) {
      startNativeJob(job);
    }
  }
}

function getSharedHostPort() {
  if (sharedHostPort) return sharedHostPort;
  const port = chrome.runtime.connectNative(HOST);
  sharedHostPort = port;

  port.onMessage.addListener(msg => {
    if (!msg) return;
    if (msg.jobId && pendingRpc.has(msg.jobId)) {
      const rpc = pendingRpc.get(msg.jobId);
      pendingRpc.delete(msg.jobId);
      rpc.resolve(msg);
      return;
    }
    if (!msg.jobId && msg.engine && pendingRpc.has('__ping__')) {
      const rpc = pendingRpc.get('__ping__');
      pendingRpc.delete('__ping__');
      rpc.resolve(msg);
      return;
    }
    if (msg.jobId) {
      onNativeEvent(msg).catch(() => {});
    }
  });

  port.onDisconnect.addListener(() => {
    const err = chrome.runtime.lastError;
    const detail = (err && err.message) || 'Native Host bağlantısı kesildi.';
    if (sharedHostPort === port) sharedHostPort = null;
    for (const [key, rpc] of pendingRpc.entries()) {
      pendingRpc.delete(key);
      rpc.reject(new Error(detail));
    }
    nativePorts.clear();
    getJobs().then(jobs => {
      for (const job of Object.values(jobs)) {
        if (job.state === 'running' || job.state === 'downloading') {
          finishJob(job.jobId, { ok: false, status: 'Bağlantı kesildi', error: detail });
        }
      }
    }).catch(() => {});
  });

  return port;
}

function connectHost(jobId) {
  const port = getSharedHostPort();
  nativePorts.set(jobId, port);
  return port;
}

async function startNativeJob(job) {
  try {
    const settings = await getSettings();
    const rawJobs = (job.jobs !== undefined && job.jobs !== null) ? job.jobs : settings.jobs;
    const jobs = normalizeJobs(rawJobs);
    const port = connectHost(job.jobId);
    const hdrs = lookupHeaders(job.url);
    const referer = sanitizeHttpHeaderUrl(job.referer || hdrs.referer || '');
    const origin = sanitizeHttpHeaderUrl(job.origin || hdrs.origin || '');
    const payload = {
      action: 'download',
      jobId: job.jobId,
      type: job.type,
      quality: job.quality,
      url: job.url,
      jobs,
      clip: job.clip || null,
      channel: job.channel || '',
      title: job.title || '',
      audioLang: job.audioLang || '',
      sourceKind: job.sourceKind || 'auto'
    };
    if (referer) payload.referer = referer;
    if (origin) payload.origin = origin;
    if (job.suggestedFilename) payload.suggestedFilename = job.suggestedFilename;
    if (typeof navigator !== 'undefined' && navigator.userAgent) {
      payload.userAgent = navigator.userAgent;
    }
    const cookieHeader = await getCookieHeaderForUrl(job.url);
    if (cookieHeader) payload.cookie = cookieHeader;
    if (isYoutubeUrl(job.url)) {
      let targetTabId = job.tabId;
      if ((targetTabId === null || targetTabId === undefined) && chrome.tabs && chrome.tabs.query) {
        try {
          const activeTabs = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
          if (activeTabs && activeTabs[0]) targetTabId = activeTabs[0].id;
        } catch (_) {}
      }
      if (targetTabId !== null && targetTabId !== undefined) {
        const direct = ytDirectStreams.get(targetTabId);
        if (direct && Date.now() - direct.updatedAt < YT_DIRECT_TTL_MS) {
          if (direct.videoUrl) payload.directVideoUrl = direct.videoUrl;
          if (direct.audioUrl) payload.directAudioUrl = direct.audioUrl;
        }
      }
    }
    upsertJobLogEntry(
      job,
      {
        state: 'running',
        title: job.title || job.label || job.url,
        type: job.type,
        quality: job.quality,
        url: job.url
      },
      {
        level: 'info',
        stage: 'start',
        text: `Başlatıldı: ${job.type} (${job.quality}) · jobs=${jobs} · cookie=${cookieHeader ? 'evet' : 'hayır'} · hybridVideo=${payload.directVideoUrl ? 'evet' : 'hayır'} · hybridAudio=${payload.directAudioUrl ? 'evet' : 'hayır'}`
      }
    ).catch(() => {});
    port.postMessage(payload);
  } catch (e) {
    await finishJob(job.jobId, {
      ok: false,
      state: 'failed',
      status: 'Hata',
      error: (e && (e.stack || e.message)) || 'Native Host başlatılamadı.'
    });
  }
}

function probeNative(url, opts = {}) {
  return new Promise((resolve, reject) => {
    const jobId = 'probe-' + Date.now().toString(36) + '-' + Math.random().toString(36).slice(2, 8);
    let port;
    try { port = chrome.runtime.connectNative(HOST); }
    catch (e) { reject(new Error((e && e.message) || 'Native Host başlatılamadı.')); return; }

    let settled = false;
    const timer = setTimeout(() => {
      finish(false, { ok: false, error: 'Akış çözümleme zaman aşımı.' });
    }, 20000);

    const finish = (ok, data) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      try { port.disconnect(); } catch (_) {}
      if (ok) resolve(data);
      else reject(new Error((data && data.error) || 'Çözümleme başarısız.'));
    };

    port.onMessage.addListener(msg => {
      if (!msg) return;
      if (msg.ok) finish(true, msg);
      else finish(false, msg);
    });

    port.onDisconnect.addListener(() => {
      const err = chrome.runtime.lastError;
      finish(false, { error: (err && err.message) || 'Native Host kapandı.' });
    });

    try {
      const hdrs = lookupHeaders(url);
      const req = { action: 'probe', jobId, url };
      const referer = sanitizeHttpHeaderUrl(opts.referer || hdrs.referer || '');
      const origin = sanitizeHttpHeaderUrl(opts.origin || hdrs.origin || '');
      if (referer) req.referer = referer;
      if (origin) req.origin = origin;
      if (!isYoutubeUrl(url) && typeof navigator !== 'undefined' && navigator.userAgent) {
        req.userAgent = navigator.userAgent;
      }
      port.postMessage(req);
    } catch (e) {
      finish(false, { error: (e && e.message) || 'Probe isteği gönderilemedi.' });
    }
  });
}

function probePlaylistNative(url) {
  return new Promise((resolve, reject) => {
    const jobId = 'playlist-' + Date.now().toString(36);
    let port;
    try { port = chrome.runtime.connectNative(HOST); }
    catch (e) { reject(new Error((e && e.message) || 'Native Host başlatılamadı.')); return; }
    let settled = false;
    const finish = (ok, value) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      try { port.disconnect(); } catch (_) {}
      if (ok) resolve(value); else reject(new Error(value.error || 'Oynatma listesi alınamadı.'));
    };
    const timer = setTimeout(() => finish(false, { error: 'Oynatma listesi çözümleme zaman aşımı.' }), 30000);
    port.onMessage.addListener(msg => {
      if (msg && msg.action === 'playlist_result') finish(!!msg.ok, msg);
    });
    port.onDisconnect.addListener(() => finish(false, { error: chrome.runtime.lastError?.message || 'Native Host bağlantısı kesildi.' }));
    try { port.postMessage({ action: 'playlist', jobId, url }); }
    catch (e) { finish(false, { error: e.message }); }
  });
}

async function startChromeDownload(job, fileUrl, fileName) {
  const safeName = String(fileName || 'ruvitube').replace(/[\\/:*?"<>|]+/g, '_').slice(0, 180);
  const id = await chrome.downloads.download({
    url: fileUrl,
    filename: 'RuviTube/' + safeName,
    conflictAction: 'uniquify',
    saveAs: false
  });
  downloadIndex.set(id, job.jobId);
  const updated = await patchJob(job.jobId, {
    downloadId: id,
    fileName: safeName,
    state: 'downloading',
    percent: 99,
    status: chrome.i18n.getMessage('statusHandoff') || "Chrome İndirilenler'e aktarılıyor..."
  });
  if (updated) broadcast(updated);
}

chrome.downloads.onChanged.addListener(delta => {
  if (!delta || delta.id === undefined || !delta.state) return;
  const state = delta.state.current;
  if (state !== 'complete' && state !== 'interrupted') return;
  const jobId = downloadIndex.get(delta.id);
  if (!jobId) return;
  downloadIndex.delete(delta.id);
  if (state === 'complete') {
    finishJob(jobId, { ok: true, percent: 100, status: 'Tamamlandı' });
  } else {
    const reason = (delta.error && delta.error.current) || 'indirme kesildi';
    finishJob(jobId, { ok: false, percent: 0, status: 'Hata', error: 'Chrome indirme hatası: ' + reason });
  }
});

async function onNativeEvent(msg) {
  const jobId = msg.jobId;
  if (!jobId) return;
  const jobs = await getJobs();
  const job = jobs[jobId];
  if (!job) return;

  if (msg.ready && msg.fileUrl && msg.fileName) {
    try {
      await startChromeDownload(job, msg.fileUrl, msg.fileName);
    } catch (e) {
      await finishJob(jobId, { ok: false, status: 'Hata', error: (e && e.message) || 'Chrome indirmesi başlatılamadı.' });
    }
    return;
  }

  if (msg.done) {
    await finishJob(jobId, {
      ok: msg.ok !== false,
      percent: msg.ok === false ? 0 : (typeof msg.percent === 'number' ? msg.percent : (job.percent || 100)),
      status: msg.status || (msg.ok === false ? 'Hata' : 'Tamamlandı'),
      error: msg.error || '',
      stage: msg.stage || job.stage || '',
      fileName: msg.fileName || job.fileName || '',
      filePath: msg.filePath || job.filePath || ''
    });
    return;
  }

  if (msg.percent !== undefined || msg.status) {
    if ((msg.stageDetail || msg.status) && msg.stage !== 'ruvic_convert') {
      const detail = String(msg.stageDetail || msg.status);
      const lvl = /403|hata|error|fail|kesildi/i.test(detail) ? 'warn' : 'info';
      upsertJobLogEntry(job, { state: job.state || 'running' }, {
        level: lvl,
        stage: msg.stage || '',
        text: detail
      }).catch(() => {});
    }
    const updated = await patchJob(jobId, {
      percent: typeof msg.percent === 'number' ? msg.percent : job.percent,
      status: msg.status || job.status,
      speed: msg.speed || '',
      eta: msg.eta || '',
      stage: msg.stage || job.stage || ''
    });
    if (updated) broadcast(updated);
  }
}

function shellNative(op, filePath) {
  return new Promise((resolve, reject) => {
    let port;
    try { port = chrome.runtime.connectNative(HOST); }
    catch (e) { reject(new Error((e && e.message) || 'Native Host bağlantısı kurulamadı.')); return; }
    let settled = false;
    const done = (ok, error) => {
      if (settled) return;
      settled = true;
      try { port.disconnect(); } catch (_) {}
      ok ? resolve() : reject(new Error(error || 'İşlem başarısız.'));
    };
    port.onMessage.addListener(msg => {
      if (msg && msg.ok === false) done(false, msg.error);
      else done(true);
    });
    port.onDisconnect.addListener(() => {
      const err = chrome.runtime.lastError;
      done(false, (err && err.message) || 'Native Host bağlantısı kesildi.');
    });
    try { port.postMessage({ action: op, filePath: filePath || '' }); }
    catch (e) { done(false, (e && e.message) || 'Mesaj gönderilemedi.'); }
  });
}

function checkNativeHost() {
  return new Promise(resolve => {
    let settled = false;
    const finish = res => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      pendingRpc.delete('__ping__');
      resolve(res);
    };
    const timer = setTimeout(() => finish({ ok: false, error: 'Native Host yanıt vermedi.' }), 2500);
    pendingRpc.set('__ping__', {
      resolve: msg => finish({
        ok: true,
        version: msg && msg.version ? String(msg.version) : '',
        engine: msg && msg.engine ? String(msg.engine) : '',
        capabilities: Array.isArray(msg && msg.capabilities) ? msg.capabilities : []
      }),
      reject: err => finish({ ok: false, error: (err && err.message) || 'Native Host kurulu değil.' })
    });
    try {
      const port = getSharedHostPort();
      port.postMessage({ action: 'ping' });
    } catch (e) {
      finish({ ok: false, error: (e && e.message) || 'Native Host bağlantısı kurulamadı.' });
    }
  });
}

/* --------------------------------------------------- Per-tab media capture */

function recordHeaders(url, requestHeaders) {
  if (!isDownloadableUrl(url) || !Array.isArray(requestHeaders)) return;
  let referer = '';
  let origin = '';
  for (const h of requestHeaders) {
    const name = String(h && h.name || '').toLowerCase();
    if (name === 'referer' && h.value) referer = sanitizeHttpHeaderUrl(h.value);
    else if (name === 'origin' && h.value) origin = sanitizeHttpHeaderUrl(h.value);
  }
  if (!referer && !origin) return;
  const now = Date.now();
  if (headerCache.size >= MAX_HEADERS) {
    for (const [k, v] of headerCache.entries()) {
      if (now - v.ts > HEADER_TTL_MS) headerCache.delete(k);
    }
    if (headerCache.size >= MAX_HEADERS) {
      const oldest = headerCache.keys().next().value;
      if (oldest !== undefined) headerCache.delete(oldest);
    }
  }
  headerCache.set(url, { referer, origin, ts: now });
}

function lookupHeaders(url) {
  const entry = headerCache.get(url);
  if (!entry) return { referer: '', origin: '' };
  if (Date.now() - entry.ts > HEADER_TTL_MS) {
    headerCache.delete(url);
    return { referer: '', origin: '' };
  }
  return { referer: entry.referer, origin: entry.origin };
}

function getHeaderValue(headers, name) {
  if (!Array.isArray(headers)) return '';
  const target = name.toLowerCase();
  for (const h of headers) {
    if (h && String(h.name || '').toLowerCase() === target) {
      return String(h.value || '').trim();
    }
  }
  return '';
}

function parseContentLength(headers) {
  const cr = getHeaderValue(headers, 'content-range');
  if (cr) {
    const m = /\/(\d+)\s*$/.exec(cr);
    if (m) return Number(m[1]) || 0;
  }
  const cl = getHeaderValue(headers, 'content-length');
  if (cl && /^\d+$/.test(cl)) return Number(cl) || 0;
  return 0;
}

function parseDispositionFilename(headers) {
  const cd = getHeaderValue(headers, 'content-disposition');
  if (!cd) return '';
  const utf8 = /filename\*\s*=\s*UTF-8''([^;\r\n]+)/i.exec(cd);
  if (utf8) {
    try { return decodeURIComponent(utf8[1].trim().replace(/^["']|["']$/g, '')); } catch (_) {}
  }
  const basic = /filename\s*=\s*"?([^";\r\n]+)"?/i.exec(cd);
  return basic ? basic[1].trim() : '';
}

function urlFolder(rawUrl) {
  try {
    const u = new URL(rawUrl);
    const idx = u.pathname.lastIndexOf('/');
    return u.origin + (idx >= 0 ? u.pathname.slice(0, idx + 1) : '/');
  } catch (_) {
    return '';
  }
}

function filenameFromUrl(rawUrl) {
  try {
    const u = new URL(rawUrl);
    const seg = decodeURIComponent(u.pathname.split('/').filter(Boolean).pop() || '');
    return seg.slice(0, 140);
  } catch (_) {
    return '';
  }
}

function classifyNetworkMedia(url, headers) {
  if (!isDownloadableUrl(url)) return null;
  // Ignore YouTube CDN playback chunk bursts (YouTube uses dedicated resolver)
  if (/^https?:\/\/[^/]*googlevideo\.com\/videoplayback\b/i.test(url)) return null;

  let pathname = '';
  try { pathname = new URL(url).pathname.toLowerCase(); } catch (_) { return null; }

  const rawMime = getHeaderValue(headers, 'content-type').split(';')[0].trim().toLowerCase();
  const size = parseContentLength(headers);
  const dispositionName = parseDispositionFilename(headers);
  const extMatch = /\.([a-z0-9]{2,5})$/i.exec(pathname);
  const pathExt = extMatch ? extMatch[1].toLowerCase() : '';

  if (pathExt === 'm3u8' || rawMime.includes('mpegurl')) {
    return { kind: 'hls', container: 'm3u8', mime: rawMime || 'application/vnd.apple.mpegurl', size, filename: dispositionName };
  }
  if (pathExt === 'mpd' || rawMime.includes('dash+xml')) {
    return { kind: 'dash', container: 'mpd', mime: rawMime || 'application/dash+xml', size, filename: dispositionName };
  }
  if (pathExt === 'vtt' || pathExt === 'srt' || pathExt === 'sbv' || rawMime === 'text/vtt' || rawMime === 'application/x-subrip' || rawMime === 'text/srt') {
    return { kind: 'subtitle', container: pathExt || (rawMime === 'text/vtt' ? 'vtt' : 'srt'), mime: rawMime || 'text/vtt', size, filename: dispositionName };
  }

  const isChunkExt = pathExt === 'ts' || pathExt === 'm4s';
  const isNumberedSegment = /(?:^|\/)(?:seg|segment|chunk|frag|part|media)[_-]?\d+\.(?:ts|m4s|mp4|aac)$/i.test(pathname)
    || /\/\d{3,}\.(?:ts|m4s)$/i.test(pathname);
  if (isChunkExt || isNumberedSegment || rawMime === 'video/mp2t' || rawMime === 'video/iso.segment') {
    return {
      kind: 'video',
      container: pathExt || 'ts',
      mime: rawMime || 'video/mp2t',
      size,
      filename: dispositionName,
      isSegment: true,
      folder: urlFolder(url)
    };
  }

  if (rawMime.startsWith('video/') || /^(mp4|webm|mkv|mov|flv|m4v)$/.test(pathExt)) {
    if (size > 0 && size < 64 * 1024) return null;
    const container = pathExt || (rawMime.includes('webm') ? 'webm' : (rawMime.includes('mp4') ? 'mp4' : 'mp4'));
    return { kind: 'video', container, mime: rawMime || `video/${container}`, size, filename: dispositionName };
  }

  if (rawMime.startsWith('audio/') || /^(mp3|m4a|aac|ogg|opus|flac|wav)$/.test(pathExt)) {
    if (size > 0 && size < 32 * 1024) return null;
    const container = pathExt || (rawMime.includes('mpeg') ? 'mp3' : (rawMime.includes('webm') ? 'opus' : (rawMime.includes('mp4') || rawMime.includes('aac') ? 'm4a' : 'mp3')));
    return { kind: 'audio', container, mime: rawMime || `audio/${container}`, size, filename: dispositionName };
  }

  return null;
}

function inferContainerFromUrl(url, kind) {
  try {
    const p = new URL(url).pathname.toLowerCase();
    const m = /\.([a-z0-9]{2,5})$/i.exec(p);
    if (m) return m[1];
  } catch (_) {}
  if (kind === 'hls') return 'm3u8';
  if (kind === 'dash') return 'mpd';
  if (kind === 'audio') return 'm4a';
  if (kind === 'subtitle') return 'vtt';
  return 'mp4';
}

async function upsertTabMedia(tabId, patchItem, options = {}) {
  if (tabId === null || tabId === undefined || tabId < 0) return;
  const key = String(tabId);
  await withMediaLock(async () => {
    const map = await getTabMediaMap();
    const entry = map[key] || {
      tabId,
      url: options.pageUrl || '',
      title: options.pageTitle || '',
      drmDetected: false,
      items: [],
      updatedAt: Date.now()
    };
    if (options.pageUrl) entry.url = options.pageUrl;
    if (options.pageTitle) entry.title = options.pageTitle;
    if (options.drmDetected) entry.drmDetected = true;
    entry.updatedAt = Date.now();

    if (patchItem && isDownloadableUrl(patchItem.url)) {
      const folder = patchItem.folder || urlFolder(patchItem.url);
      if (patchItem.isSegment && folder) {
        const hasManifest = entry.items.some(it => (it.kind === 'hls' || it.kind === 'dash') && urlFolder(it.url) === folder);
        if (hasManifest) {
          map[key] = entry;
          await persistTabMedia(map);
          return;
        }
      }

      const dedupKey = patchItem.isSegment && folder ? `seg:${folder}` : patchItem.url;
      const existing = entry.items.find(it => (it.dedupKey || it.url) === dedupKey);
      const cleanName = patchItem.filename || filenameFromUrl(patchItem.url) || '';
      const container = patchItem.container || inferContainerFromUrl(patchItem.url, patchItem.kind);

      if (existing) {
        existing.url = patchItem.url;
        existing.kind = patchItem.kind || existing.kind;
        existing.container = container || existing.container;
        if (patchItem.mime) existing.mime = patchItem.mime;
        if (patchItem.size > (existing.size || 0)) existing.size = patchItem.size;
        if (cleanName && !existing.filename) existing.filename = cleanName;
        if (patchItem.title) existing.title = patchItem.title;
        if (patchItem.referer) existing.referer = patchItem.referer;
        if (patchItem.origin) existing.origin = patchItem.origin;
        if (patchItem.drm) existing.drm = true;
        if (patchItem.isSegment) existing.segmentCount = (existing.segmentCount || 1) + 1;
        existing.updatedAt = Date.now();
      } else {
        if (entry.items.length >= MAX_ITEMS_PER_TAB) {
          entry.items.shift();
        }
        entry.items.push({
          id: 'm-' + Date.now().toString(36) + '-' + Math.random().toString(36).slice(2, 7),
          dedupKey,
          url: patchItem.url,
          kind: patchItem.kind || 'video',
          container,
          mime: patchItem.mime || '',
          size: Number(patchItem.size) || 0,
          filename: cleanName,
          title: patchItem.title || entry.title || cleanName || patchItem.url,
          referer: patchItem.referer || '',
          origin: patchItem.origin || '',
          drm: Boolean(patchItem.drm),
          isSegment: Boolean(patchItem.isSegment),
          segmentCount: patchItem.isSegment ? 1 : 0,
          source: patchItem.source || 'network',
          updatedAt: Date.now()
        });
      }
    }

    map[key] = entry;
    await persistTabMedia(map);
  });
  await syncBadge();
}

async function clearTabMediaEntry(tabId, nextUrl) {
  if (tabId === null || tabId === undefined || tabId < 0) return;
  const key = String(tabId);
  await withMediaLock(async () => {
    const map = await getTabMediaMap();
    if (nextUrl === null) {
      delete map[key];
    } else {
      map[key] = {
        tabId,
        url: nextUrl || '',
        title: '',
        drmDetected: false,
        items: [],
        updatedAt: Date.now()
      };
    }
    await persistTabMedia(map);
  });
  await syncBadge();
}

if (chrome.webRequest) {
  if (chrome.webRequest.onBeforeSendHeaders) {
    const listener = d => {
      if (d.tabId < 0) return;
      recordHeaders(d.url, d.requestHeaders);
      recordYtDirectStream(d.tabId, d.url);
    };
    const filter = { urls: ['http://*/*', 'https://*/*'] };
    try {
      chrome.webRequest.onBeforeSendHeaders.addListener(listener, filter, ['requestHeaders', 'extraHeaders']);
    } catch (_) {
      try {
        chrome.webRequest.onBeforeSendHeaders.addListener(listener, filter, ['requestHeaders']);
      } catch (_) {}
    }
  }

  if (chrome.webRequest.onHeadersReceived) {
    chrome.webRequest.onHeadersReceived.addListener(
      d => {
        if (d.tabId < 0) return;
        if (typeof d.statusCode === 'number' && (d.statusCode < 200 || d.statusCode >= 400)) return;
        const info = classifyNetworkMedia(d.url, d.responseHeaders);
        if (!info) return;
        const hdrs = lookupHeaders(d.url);
        upsertTabMedia(d.tabId, {
          url: d.url,
          kind: info.kind,
          container: info.container,
          mime: info.mime,
          size: info.size,
          filename: info.filename,
          isSegment: info.isSegment,
          folder: info.folder,
          referer: hdrs.referer,
          origin: hdrs.origin,
          source: 'network'
        }).catch(() => {});
      },
      { urls: ['http://*/*', 'https://*/*'] },
      ['responseHeaders']
    );
  }
}

if (chrome.tabs) {
  if (chrome.tabs.onUpdated) {
    chrome.tabs.onUpdated.addListener((tabId, changeInfo, tab) => {
      if (tabId < 0 || !changeInfo.url) return;
      withMediaLock(async () => {
        const map = await getTabMediaMap();
        const prev = map[String(tabId)];
        let sameDoc = false;
        let sameYtVideo = false;
        if (prev && prev.url) {
          try {
            const a = new URL(prev.url);
            const b = new URL(changeInfo.url);
            sameDoc = (a.origin === b.origin && a.pathname === b.pathname);
            const av = a.searchParams.get('v') || '';
            const bv = b.searchParams.get('v') || '';
            if (av && bv && av === bv) sameYtVideo = true;
            else if (sameDoc && /^\/(?:shorts|live|embed)\//.test(a.pathname)) sameYtVideo = true;
          } catch (_) {}
        }
        if (!sameYtVideo) ytDirectStreams.delete(tabId);
        if (!sameDoc) {
          map[String(tabId)] = {
            tabId,
            url: changeInfo.url,
            title: (tab && tab.title) || '',
            drmDetected: false,
            items: [],
            updatedAt: Date.now()
          };
          await persistTabMedia(map);
        }
      }).then(() => syncBadge()).catch(() => {});
    });
  }

  if (chrome.tabs.onRemoved) {
    chrome.tabs.onRemoved.addListener(tabId => {
      ytDirectStreams.delete(tabId);
      clearTabMediaEntry(tabId, null).catch(() => {});
    });
  }

  if (chrome.tabs.onActivated) {
    chrome.tabs.onActivated.addListener(() => {
      syncBadge().catch(() => {});
    });
  }
}

async function resolveTabMedia(tabId, forceDomScan = false) {
  let tab = null;
  if (typeof tabId === 'number' && tabId >= 0) {
    tab = await chrome.tabs.get(tabId).catch(() => null);
  } else {
    const tabs = await chrome.tabs.query({ active: true, lastFocusedWindow: true }).catch(() => []);
    tab = tabs && tabs[0] ? tabs[0] : null;
  }

  const resolvedTabId = tab && typeof tab.id === 'number' ? tab.id : (typeof tabId === 'number' ? tabId : -1);
  const pageUrl = (tab && tab.url) || '';
  const pageTitle = (tab && tab.title) || '';
  const yt = isYoutubeUrl(pageUrl);

  let entry = (await getTabMediaMap())[String(resolvedTabId)] || {
    tabId: resolvedTabId,
    url: pageUrl,
    title: pageTitle,
    drmDetected: false,
    items: []
  };

  if (resolvedTabId >= 0 && !yt && isDownloadableUrl(pageUrl) && (forceDomScan || !entry.drmDetected || !entry.items || entry.items.length === 0)) {
    const domRes = await chrome.tabs.sendMessage(resolvedTabId, { action: 'scan_dom_media' }).catch(() => null);
    if (domRes && domRes.ok) {
      if (domRes.drmDetected) {
        await upsertTabMedia(resolvedTabId, null, { pageUrl, pageTitle: domRes.title || pageTitle, drmDetected: true });
      }
      if (Array.isArray(domRes.items)) {
        for (const item of domRes.items) {
          await upsertTabMedia(resolvedTabId, Object.assign({ source: 'dom' }, item), {
            pageUrl,
            pageTitle: domRes.title || pageTitle,
            drmDetected: Boolean(item.drm)
          });
        }
      }
      entry = (await getTabMediaMap())[String(resolvedTabId)] || entry;
    }
  }

  return {
    ok: true,
    tabId: resolvedTabId,
    url: pageUrl || entry.url || '',
    title: pageTitle || entry.title || '',
    isYouTube: yt,
    drmDetected: Boolean(entry.drmDetected),
    media: Array.isArray(entry.items) ? entry.items.slice() : []
  };
}

/* -------------------------------------------------------- Message Router */

async function createAndQueueJob(params, tabId) {
  const settings = await getSettings();
  const type = normalizeMediaType(params.type);
  const quality = normalizeQuality(type, String(params.quality || ''));
  const url = String(params.url || '');
  const clip = normalizeClip(params.clip);
  const channel = typeof params.channel === 'string' ? params.channel.trim().slice(0, 120) : '';
  const title = typeof params.title === 'string' ? params.title.trim().slice(0, 200) : '';
  const audioLang = typeof params.audioLang === 'string' ? params.audioLang.trim().slice(0, 24) : '';
  const referer = sanitizeHttpHeaderUrl(params.referer || '');
  const origin = sanitizeHttpHeaderUrl(params.origin || '');
  const suggestedFilename = typeof params.suggestedFilename === 'string'
    ? params.suggestedFilename.trim().slice(0, 180)
    : '';
  const sourceKind = typeof params.sourceKind === 'string' && params.sourceKind.trim()
    ? params.sourceKind.trim().slice(0, 24)
    : (isYoutubeUrl(url) ? 'youtube' : 'auto');

  if (!isDownloadableUrl(url)) {
    return { ok: false, error: 'Geçerli bir HTTP/HTTPS medya adresi bulunamadı.' };
  }
  if (clip === false) {
    return { ok: false, error: 'Geçersiz zaman aralığı.' };
  }

  const jobId = (self.crypto && crypto.randomUUID) ? crypto.randomUUID()
    : Date.now().toString(36) + '-' + Math.random().toString(36).slice(2, 10);
  const rawJobs = (params.jobs !== undefined && params.jobs !== null)
    ? params.jobs
    : (params.jobsCount !== undefined && params.jobsCount !== null ? params.jobsCount : settings.jobs);
  const jobsCount = normalizeJobs(rawJobs);

  const job = {
    jobId,
    tabId: (typeof tabId === 'number' && tabId >= 0) ? tabId : null,
    type,
    quality,
    jobs: jobsCount,
    url,
    clip,
    channel,
    title,
    audioLang,
    referer,
    origin,
    suggestedFilename,
    sourceKind,
    label: params.label ? String(params.label).slice(0, 80) : labelFor(type, quality, clip, title || suggestedFilename),
    state: 'queued',
    percent: 0,
    status: chrome.i18n.getMessage('statusPreparing') || 'Hazırlanıyor...',
    createdAt: Date.now(),
    updatedAt: Date.now()
  };

  const promoted = await withLock(async () => {
    const jobs = await getJobs();
    jobs[jobId] = job;
    const list = promoteQueuedLocked(jobs);
    await persist(jobs);
    return list;
  });

  await syncBadge();
  for (const p of promoted) {
    startNativeJob(p);
  }
  return { ok: true, jobId, label: job.label, jobs: jobsCount };
}

chrome.runtime.onMessage.addListener((message, sender, sendResponse) => {
  if (!message) return;

  if (message.target === 'getube-bg' || message.target === 'ruvitube-bg') {
    if (message.action === 'keepalive') { sendResponse({ ok: true }); return; }
    onNativeEvent(message).catch(() => {});
    sendResponse({ ok: true });
    return;
  }
  if (message.target) return;

  if (message.action === 'media_hint') {
    const tabId = sender && sender.tab ? sender.tab.id : -1;
    if (tabId >= 0) {
      const hdrs = message.url ? lookupHeaders(message.url) : { referer: '', origin: '' };
      const item = message.kind === 'drm' || !message.url ? null : {
        url: message.url,
        kind: message.kind,
        title: message.title || '',
        drm: Boolean(message.drm),
        referer: message.referer || hdrs.referer || message.pageUrl || '',
        origin: hdrs.origin || '',
        source: 'hint'
      };
      upsertTabMedia(tabId, item, {
        pageUrl: message.pageUrl || '',
        pageTitle: message.title || '',
        drmDetected: Boolean(message.drm)
      }).catch(() => {});
    }
    sendResponse({ ok: true });
    return;
  }

  if (message.action === 'get_tab_media') {
    const reqTabId = typeof message.tabId === 'number' ? message.tabId : undefined;
    resolveTabMedia(reqTabId, Boolean(message.scanDom))
      .then(sendResponse)
      .catch(e => sendResponse({ ok: false, error: (e && e.message) || 'Sekme medyası okunamadı.' }));
    return true;
  }

  if (message.action === 'clear_tab_media') {
    const reqTabId = typeof message.tabId === 'number' ? message.tabId : -1;
    clearTabMediaEntry(reqTabId, '')
      .then(() => sendResponse({ ok: true }))
      .catch(() => sendResponse({ ok: false }));
    return true;
  }

  if (message.action === 'check_native_host') {
    checkNativeHost()
      .then(res => sendResponse(res))
      .catch(e => sendResponse({ ok: false, error: (e && e.message) || 'Native Host kontrolü başarısız.' }));
    return true;
  }

  if (message.action === 'download_all_in_one') {
    chrome.downloads.download({
      url: ALL_IN_ONE_URL,
      filename: 'RuviTube-AllInOne.cmd',
      saveAs: false
    }, downloadId => {
      const err = chrome.runtime.lastError;
      if (err) {
        sendResponse({ ok: false, error: err.message });
      } else {
        sendResponse({ ok: true, downloadId });
      }
    });
    return true;
  }

  if (message.action === 'open_downloads') {
    openDownloadsPage();
    sendResponse({ ok: true });
    return;
  }

  if (message.action === 'open_file' || message.action === 'open_folder') {
    const op = message.action;
    const filePath = String(message.filePath || '');
    shellNative(op, filePath)
      .then(() => sendResponse({ ok: true }))
      .catch(e => sendResponse({ ok: false, error: (e && e.message) || 'İşlem başarısız.' }));
    return true;
  }

  if (message.action === 'probe_video') {
    const url = String(message.url || '');
    if (!isYoutubeUrl(url)) {
      sendResponse({ ok: false, error: 'Geçerli bir YouTube adresi değil.' });
      return;
    }
    probeNative(url)
      .then(data => sendResponse({ ok: true, data }))
      .catch(e => sendResponse({ ok: false, error: (e && e.message) || 'Çözümleme hatası.' }));
    return true;
  }

  if (message.action === 'probe_media') {
    const url = String(message.url || '');
    if (!isDownloadableUrl(url)) {
      sendResponse({ ok: false, error: 'Geçerli bir HTTP/HTTPS adresi değil.' });
      return;
    }
    probeNative(url, { referer: message.referer, origin: message.origin })
      .then(data => sendResponse({ ok: true, data }))
      .catch(e => sendResponse({ ok: false, error: (e && e.message) || 'Medya çözümleme hatası.' }));
    return true;
  }

  if (message.action === 'download_playlist' || message.action === 'playlist') {
    const url = String(message.url || '');
    if (!/^https:\/\/(?:www\.|m\.|music\.)?youtube\.com\/(?:watch\?[^#]*&)?playlist\?[^#]*list=[\w-]+/.test(url)
      && !/^https:\/\/(?:www\.|m\.|music\.)?youtube\.com\/(?:watch\?[^#]*&)?[^#]*list=[\w-]+/.test(url)) {
      sendResponse({ ok: false, error: 'YouTube oynatma listesi bağlantısı geçersiz.' });
      return;
    }
    (async () => {
      const host = await checkNativeHost();
      if (!host.ok) throw new Error(host.error || 'Native Host kurulmamış.');
      if (!host.version || compareVersions(host.version, '2.2.0') < 0) {
        throw new Error('Oynatma listesi için Native Host 2.2.0 gerekli. All-in-One kurulumunu bir kez yeniden çalıştırın.');
      }
      const result = await probePlaylistNative(url);
      const entries = Array.isArray(result.entries) ? result.entries.slice(0, 100) : [];
      if (!entries.length) throw new Error('Oynatma listesinde indirilebilir video bulunamadı.');
      const type = normalizeMediaType(message.type);
      const quality = normalizeQuality(type, String(message.quality || ''));
      const settings = await getSettings();
      const jobsCount = normalizeJobs(message.jobs ?? settings.jobs);
      const tabId = sender && sender.tab ? sender.tab.id : null;
      const now = Date.now();
      const queuedJobs = entries.map((entry, idx) => {
        const jobId = (self.crypto && crypto.randomUUID) ? crypto.randomUUID()
          : now.toString(36) + '-' + idx + '-' + Math.random().toString(36).slice(2, 8);
        const title = String(entry.title || `Liste videosu ${entry.index}`).slice(0, 200);
        return {
          jobId, tabId, type, quality, jobs: jobsCount, url: entry.url,
          clip: null, channel: '', title, audioLang: '', sourceKind: 'youtube',
          label: `${entry.index}. ${title}`.slice(0, 80),
          state: 'queued', percent: 0, status: 'Hazırlanıyor...', createdAt: now + idx, updatedAt: now
        };
      });
      const promoted = await withLock(async () => {
        const jobs = await getJobs();
        for (const job of queuedJobs) jobs[job.jobId] = job;
        const list = promoteQueuedLocked(jobs);
        await persist(jobs);
        return list;
      });
      await syncBadge();
      for (const p of promoted) startNativeJob(p);
      return { ok: true, count: entries.length };
    })().then(sendResponse).catch(error => sendResponse({ ok: false, error: error.message || 'Liste indirilemedi.' }));
    return true;
  }

  if (message.action === 'get_job_logs') {
    getJobLogs().then(logs => sendResponse({ ok: true, logs })).catch(() => sendResponse({ ok: true, logs: [] }));
    return true;
  }

  if (message.action === 'clear_job_logs') {
    withJobLogLock(async () => {
      jobLogsCache = [];
      await chrome.storage.local.set({ [JOB_LOGS_KEY]: [] });
    }).then(() => sendResponse({ ok: true })).catch(() => sendResponse({ ok: false }));
    return true;
  }

  if (message.action === 'get_jobs') {
    getJobs().then(async jobs => {
      const now = Date.now();
      for (const job of Object.values(jobs)) {
        const stale = (job.state === 'running' || job.state === 'downloading' || job.state === 'queued')
          && job.updatedAt && now - job.updatedAt > 40 * 60 * 1000;
        if (!stale) continue;
        job.state = 'failed';
        job.ok = false;
        job.status = 'Zaman aşımı';
        job.error = 'İş 40 dakikadır güncellenmedi.';
        job.updatedAt = now;
      }
      await persist(jobs).catch(() => {});
      sendResponse({
        ok: true,
        jobs: Object.values(jobs)
          .sort((a, b) => b.createdAt - a.createdAt)
          .slice(0, 20)
          .map(publicJob)
      });
    });
    return true;
  }

  if (message.action === 'cancel_job') {
    const jobId = String(message.jobId || '');
    const activePort = nativePorts.get(jobId);
    if (activePort) {
      try { activePort.postMessage({ action: 'cancel', jobId }); } catch (_) {}
    }
    disposePort(jobId);
    finishJob(jobId, { ok: false, status: 'İptal edildi', error: 'Kullanıcı iptal etti.' })
      .then(() => sendResponse({ ok: true }))
      .catch(() => sendResponse({ ok: false }));
    return true;
  }

  if (message.action === 'retry_job') {
    const oldJobId = String(message.jobId || '');
    (async () => {
      const jobs = await getJobs();
      const oldJob = jobs[oldJobId];
      if (!oldJob) return { ok: false, error: 'Yeniden denenecek iş bulunamadı.' };
      return createAndQueueJob(oldJob, oldJob.tabId);
    })().then(sendResponse).catch(e => sendResponse({ ok: false, error: (e && e.message) || 'İş yeniden başlatılamadı.' }));
    return true;
  }

  if (message.action !== 'download' && message.action !== 'start_download') return;

  const senderTabId = typeof message.tabId === 'number'
    ? message.tabId
    : (sender && sender.tab ? sender.tab.id : null);

  createAndQueueJob(message, senderTabId)
    .then(sendResponse)
    .catch(e => sendResponse({ ok: false, error: (e && e.message) || 'İş oluşturulamadı.' }));

  return true;
});

function refreshToolbarActionIcon() {
  if (!chrome.action || typeof chrome.action.setIcon !== 'function') return;
  try {
    chrome.action.setIcon({
      path: {
        16: 'icon16.png',
        32: 'icon32.png',
        48: 'icon48.png',
        128: 'icon128.png'
      }
    }).catch(() => {});
  } catch (_) {}
}

refreshToolbarActionIcon();

if (chrome.runtime && chrome.runtime.onStartup) {
  chrome.runtime.onStartup.addListener(() => {
    refreshToolbarActionIcon();
  });
}

chrome.runtime.onInstalled.addListener(details => {
  refreshToolbarActionIcon();
  if (details && details.reason === 'install') {
    checkNativeHost().then(r => {
      if (!r || !r.ok) {
        chrome.tabs.create({ url: chrome.runtime.getURL('options.html?setup=1') }).catch(() => {});
      }
    }).catch(() => {});
  }
  withLock(async () => {
    const jobs = await getJobs();
    for (const job of Object.values(jobs)) {
      if (job.state === 'running' || job.state === 'downloading') {
        job.state = 'failed';
        job.ok = false;
        job.status = 'Kesildi';
        job.error = 'Uzantı yeniden başlatıldı.';
        job.updatedAt = Date.now();
      }
    }
    await persist(jobs);
  }).then(() => syncBadge()).catch(() => {});
});

function compareVersions(left, right) {
  const parse = value => {
    const match = String(value || '').trim().replace(/^v/i, '').match(/^(\d+)\.(\d+)\.(\d+)(?:[-+].*)?$/);
    return match ? match.slice(1, 4).map(Number) : null;
  };
  const a = parse(left);
  const b = parse(right);
  if (!a || !b) return 0;
  for (let i = 0; i < 3; i += 1) {
    if (a[i] !== b[i]) return a[i] > b[i] ? 1 : -1;
  }
  return 0;
}

const UPDATE_NOTIFICATION_ID = 'ruvitube-update-available';

async function openUpdateDownload() {
  const stored = await chrome.storage.local.get('ruvitube.updateInfo');
  const updateInfo = stored && stored['ruvitube.updateInfo'];
  if (updateInfo?.downloadUrl) chrome.tabs.create({ url: updateInfo.downloadUrl });
}

chrome.notifications.onClicked.addListener(notificationId => {
  if (notificationId === UPDATE_NOTIFICATION_ID) openUpdateDownload().catch(() => {});
});
chrome.notifications.onButtonClicked.addListener((notificationId, buttonIndex) => {
  if (notificationId === UPDATE_NOTIFICATION_ID && buttonIndex === 0) {
    openUpdateDownload().catch(() => {});
  }
});

function startAutomaticExtensionUpdate(updateInfo) {
  return getJobs().then(jobs => {
    if (activeCount(jobs) > 0) return;
    return chrome.storage.local.get('ruvitube.autoUpdateAttemptedVersion').then(stored => {
      if (stored['ruvitube.autoUpdateAttemptedVersion'] === updateInfo.version) return;
      return chrome.storage.local.set({ 'ruvitube.autoUpdateAttemptedVersion': updateInfo.version }).then(() => {
        let port;
        try {
          port = chrome.runtime.connectNative(HOST);
        } catch (error) {
          chrome.storage.local.remove('ruvitube.autoUpdateAttemptedVersion').catch(() => {});
          chrome.storage.local.set({ 'ruvitube.updateInstallError': (error && error.message) || 'NativeHost bağlantısı kurulamadı.' }).catch(() => {});
          chrome.notifications.create('ruvitube-update-failed', {
            type: 'basic', iconUrl: chrome.runtime.getURL('icon128.png'),
            title: 'RuviTube güncellemesi kurulamadı',
            message: (error && error.message) || 'NativeHost bağlantısı kurulamadı; All-in-One kurulumunu bir kez çalıştırın.'
          });
          return;
        }

        let settled = false;
        const timer = setTimeout(() => finish(false, 'Güncelleme zaman aşımına uğradı.'), 600000);
        const finish = (ok, detail) => {
          if (settled) return;
          settled = true;
          clearTimeout(timer);
          try { port.disconnect(); } catch (_) {}
          if (ok) {
            chrome.storage.local.remove('ruvitube.updateInfo').catch(() => {});
            chrome.notifications.create('ruvitube-update-installed', {
              type: 'basic', iconUrl: chrome.runtime.getURL('icon128.png'),
              title: `RuviTube v${updateInfo.version} kuruldu`,
              message: 'Eklenti yeniden yükleniyor.'
            });
            setTimeout(() => chrome.runtime.reload(), 500);
            return;
          }
          chrome.storage.local.remove('ruvitube.autoUpdateAttemptedVersion').catch(() => {});
          chrome.storage.local.set({ 'ruvitube.updateInstallError': String(detail || 'Güncelleme kurulamadı.') }).catch(() => {});
          chrome.notifications.create('ruvitube-update-failed', {
            type: 'basic', iconUrl: chrome.runtime.getURL('icon128.png'),
            title: 'RuviTube güncellemesi kurulamadı',
            message: String(detail || 'Güncelleme aracı hata verdi.').slice(0, 240)
          });
        };

        port.onMessage.addListener(msg => {
          if (!msg || msg.action !== 'extension_update_result') return;
          finish(msg.ok === true, msg.error || 'Güncelleme tamamlanamadı.');
        });
        port.onDisconnect.addListener(() => {
          if (settled) return;
          const error = chrome.runtime.lastError;
          finish(false, (error && error.message) || 'NativeHost güncelleme sırasında kapandı.');
        });
        try {
          port.postMessage({
            action: 'install_extension_update',
            version: updateInfo.version,
            url: updateInfo.downloadUrl
          });
        } catch (error) {
          finish(false, (error && error.message) || 'Güncelleme isteği gönderilemedi.');
        }
      });
    });
  });
}

async function installPendingUpdateWhenIdle() {
  const disabled = await chrome.storage.local.get(DISABLE_UPDATE_KEY).catch(() => ({}));
  if (disabled && disabled[DISABLE_UPDATE_KEY] === true) return;
  const jobs = await getJobs();
  if (activeCount(jobs) > 0) return;
  const stored = await chrome.storage.local.get('ruvitube.updateInfo');
  if (stored['ruvitube.updateInfo']) {
    startAutomaticExtensionUpdate(stored['ruvitube.updateInfo']).catch(() => {});
  }
}

async function checkForExtensionUpdates() {
  try {
    const disabled = await chrome.storage.local.get(DISABLE_UPDATE_KEY);
    if (disabled && disabled[DISABLE_UPDATE_KEY] === true) {
      return { ok: true, skipped: true };
    }

    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 10000);
    let manifestRes;
    let releaseRes;
    try {
      [manifestRes, releaseRes] = await Promise.all([
        fetch('https://raw.githubusercontent.com/mtahiryilmazz/RuviTools/main/ruvitube/extension/manifest.json', {
          cache: 'no-store', signal: controller.signal
        }),
        fetch('https://api.github.com/repos/mtahiryilmazz/RuviTools/releases/latest', {
          cache: 'no-store', signal: controller.signal,
          headers: { Accept: 'application/vnd.github+json' }
        }).catch(() => null)
      ]);
    } finally {
      clearTimeout(timeout);
    }
    if (!manifestRes.ok) throw new Error('Güncelleme sunucusu HTTP ' + manifestRes.status);
    const sourceManifest = await manifestRes.json();
    const release = releaseRes && releaseRes.ok ? await releaseRes.json() : null;
    const sourceVersion = String(sourceManifest.version || '');
    const releaseVersion = String(release?.tag_name || '').replace(/^v/i, '');
    const remoteVersion = compareVersions(releaseVersion, sourceVersion) > 0
      ? releaseVersion
      : sourceVersion;
    const localVersion = chrome.runtime.getManifest().version;
    const hasUpdate = compareVersions(remoteVersion, localVersion) > 0;
    const updateKey = 'ruvitube.updateInfo';
    if (hasUpdate) {
      const extensionAsset = releaseVersion === remoteVersion && Array.isArray(release?.assets)
        ? release.assets.find(asset => asset.name === `RuviTube-v${remoteVersion}-chrome.zip`)
        : null;
      const hasReleasePackage = Boolean(extensionAsset?.browser_download_url);
      const updateInfo = {
        version: remoteVersion,
        checkedAt: Date.now(),
        sourceOnly: !hasReleasePackage && remoteVersion === sourceVersion,
        downloadUrl: hasReleasePackage
          ? extensionAsset.browser_download_url
          : (remoteVersion === sourceVersion
            ? 'https://github.com/mtahiryilmazz/RuviTools/archive/refs/heads/main.zip'
            : (release?.html_url || 'https://github.com/mtahiryilmazz/RuviTools/releases/latest'))
      };
      await chrome.storage.local.set({
        [updateKey]: updateInfo
      });
      hasPendingUpdate = true;
      const notified = await chrome.storage.local.get('ruvitube.notifiedUpdateVersion');
      if (notified['ruvitube.notifiedUpdateVersion'] !== remoteVersion
          && chrome.notifications && typeof chrome.notifications.create === 'function') {
        chrome.notifications.create(UPDATE_NOTIFICATION_ID, {
          type: 'basic',
          iconUrl: chrome.runtime.getURL('icon128.png'),
          title: `RuviTube v${remoteVersion} hazır`,
          message: 'GitHub’da yeni sürüm bulundu. RuviTube güncellemeyi kurup eklentiyi yeniden yükleyecek.',
          buttons: [{ title: 'Güncelleme paketini aç' }],
          priority: 2
        });
        await chrome.storage.local.set({ 'ruvitube.notifiedUpdateVersion': remoteVersion });
      }
      await chrome.storage.local.remove('ruvitube.updateInstallError');
      startAutomaticExtensionUpdate(updateInfo).catch(() => {});
      await syncBadge();
    } else {
      hasPendingUpdate = false;
      await chrome.storage.local.remove(updateKey);
      await syncBadge();
    }
    return { ok: true, hasUpdate, version: remoteVersion };
  } catch (_) {}
  return { ok: false };
}

if (chrome.alarms && typeof chrome.alarms.create === 'function') {
  chrome.alarms.create('checkUpdatesAlarm', { delayInMinutes: 1, periodInMinutes: 120 });
  chrome.alarms.onAlarm.addListener(alarm => {
    if (alarm.name === 'checkUpdatesAlarm') checkForExtensionUpdates();
  });
}
chrome.runtime.onStartup.addListener(() => checkForExtensionUpdates());
chrome.runtime.onInstalled.addListener(() => checkForExtensionUpdates());
checkForExtensionUpdates();
