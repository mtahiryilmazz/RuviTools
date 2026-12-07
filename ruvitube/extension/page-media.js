/*
 * RuviTube — Isolated-world DOM media & MAIN-probe bridge.
 * Forwards passive manifest/DRM hints to background.js and scans <video>/<audio>
 * elements on demand.
 */
(() => {
  'use strict';

  if (globalThis.__ruvitubePageMediaInstalled) return;
  globalThis.__ruvitubePageMediaInstalled = true;

  function isHttpUrl(raw) {
    return typeof raw === 'string' && /^https?:\/\//i.test(raw) && raw.length <= 8192;
  }

  function toAbsoluteHttp(raw) {
    if (!raw || typeof raw !== 'string') return '';
    try {
      const abs = new URL(raw.trim(), location.href).href;
      return isHttpUrl(abs) ? abs : '';
    } catch (_) {
      return '';
    }
  }

  function inferKindFromHint(url, mime) {
    const m = String(mime || '').toLowerCase();
    const cleanPath = String(url || '').split(/[?#]/)[0].toLowerCase();
    if (m.includes('mpegurl') || cleanPath.endsWith('.m3u8')) return 'hls';
    if (m.includes('dash+xml') || cleanPath.endsWith('.mpd')) return 'dash';
    if (m.startsWith('audio/') || /\.(mp3|m4a|aac|ogg|opus|flac|wav)$/.test(cleanPath)) return 'audio';
    if (m.includes('text/vtt') || m.includes('subrip') || /\.(vtt|srt|sbv)$/.test(cleanPath)) return 'subtitle';
    return 'video';
  }

  function safeSend(payload) {
    try {
      if (!chrome?.runtime?.id) return;
      chrome.runtime.sendMessage(payload).catch(() => {});
    } catch (_) {}
  }

  window.addEventListener('message', ev => {
    if (ev.source !== window || !ev.data || typeof ev.data !== 'object') return;
    const ch = ev.data.channel;
    if (ch === 'ruvitube-media-hint-v1') {
      const url = toAbsoluteHttp(ev.data.url);
      if (!url) return;
      safeSend({
        action: 'media_hint',
        url,
        kind: String(ev.data.kind || inferKindFromHint(url, '')),
        drm: Boolean(ev.data.drm),
        title: String(ev.data.title || document.title || '').trim(),
        pageUrl: location.href,
        referer: location.href
      });
    } else if (ch === 'ruvitube-drm-hint-v1') {
      safeSend({
        action: 'media_hint',
        url: toAbsoluteHttp(ev.data.url),
        kind: 'drm',
        drm: true,
        title: document.title || '',
        pageUrl: location.href,
        referer: location.href
      });
    }
  });

  function scanDomMedia() {
    const items = [];
    const seen = new Set();
    let drmDetected = false;
    const pageTitle = String(document.title || '').trim();

    const pushItem = (rawUrl, kindHint, mime, extra = {}) => {
      const url = toAbsoluteHttp(rawUrl);
      if (!url || seen.has(url)) return;
      seen.add(url);
      const kind = kindHint || inferKindFromHint(url, mime);
      items.push({
        url,
        kind,
        mime: String(mime || '').trim(),
        title: pageTitle,
        duration: Number.isFinite(extra.duration) && extra.duration > 0 ? Math.round(extra.duration) : 0,
        poster: extra.poster ? toAbsoluteHttp(extra.poster) : '',
        drm: Boolean(extra.drm),
        referer: location.href,
        source: 'dom'
      });
    };

    document.querySelectorAll('video, audio').forEach(el => {
      const isAudio = el.tagName === 'AUDIO';
      const hasKeys = Boolean(el.mediaKeys);
      if (hasKeys) drmDetected = true;
      const dur = Number(el.duration) || 0;
      const poster = !isAudio ? (el.getAttribute('poster') || '') : '';

      const direct = el.currentSrc || el.getAttribute('src') || '';
      if (direct) {
        pushItem(direct, isAudio ? 'audio' : '', '', { duration: dur, poster, drm: hasKeys });
      }
      el.querySelectorAll('source').forEach(srcEl => {
        const sUrl = srcEl.getAttribute('src') || '';
        const sType = srcEl.getAttribute('type') || '';
        if (sUrl) {
          pushItem(sUrl, isAudio ? 'audio' : inferKindFromHint(sUrl, sType), sType, {
            duration: dur,
            poster,
            drm: hasKeys
          });
        }
      });
      if (!isAudio) {
        el.querySelectorAll('track[src]').forEach(tr => {
          const tUrl = tr.getAttribute('src') || '';
          if (tUrl) pushItem(tUrl, 'subtitle', 'text/vtt', { drm: false });
        });
      }
    });

    const streamMeta = document.querySelector('meta[name="twitter:player:stream"], meta[property="og:video:url"], meta[property="og:audio"]');
    if (streamMeta) {
      const mUrl = streamMeta.getAttribute('content') || '';
      if (mUrl) pushItem(mUrl, inferKindFromHint(mUrl, ''), '');
    }

    return { ok: true, title: pageTitle, drmDetected, items };
  }

  chrome.runtime.onMessage.addListener((message, _sender, sendResponse) => {
    if (!message || message.action !== 'scan_dom_media') return;
    try {
      sendResponse(scanDomMedia());
    } catch (e) {
      sendResponse({ ok: false, error: (e && e.message) || 'DOM medya taraması başarısız.' });
    }
  });
})();
