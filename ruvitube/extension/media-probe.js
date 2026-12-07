/*
 * RuviTube — MAIN-world passive manifest & EME DRM observer.
 * Inspects manifest payloads already read by the page player without issuing
 * duplicate network requests, and reports EME setMediaKeys DRM usage.
 */
(() => {
  'use strict';

  if (globalThis.__ruvitubeMediaProbeInstalled) return;
  globalThis.__ruvitubeMediaProbeInstalled = true;

  const ORIGIN = location.origin === 'null' ? '*' : location.origin;
  const seenUrls = new Set();
  const MAX_SEEN = 128;

  function isHttpUrl(raw) {
    return typeof raw === 'string' && /^https?:\/\//i.test(raw) && raw.length <= 8192;
  }

  function rememberUrl(key) {
    if (seenUrls.has(key)) return false;
    if (seenUrls.size >= MAX_SEEN) {
      const first = seenUrls.values().next().value;
      if (first !== undefined) seenUrls.delete(first);
    }
    seenUrls.add(key);
    return true;
  }

  function postHint(channel, detail) {
    try {
      window.postMessage(Object.assign({ channel }, detail), ORIGIN);
    } catch (_) {}
  }

  function detectManifestDrm(kind, sample) {
    if (kind === 'hls') {
      if (/#EXT-X-SESSION-KEY\s*:/i.test(sample)) return true;
      const keyMatch = /#EXT-X-KEY\s*:[^\r\n]*/i.exec(sample);
      if (keyMatch && !/METHOD\s*=\s*NONE/i.test(keyMatch[0])) return true;
    } else if (kind === 'dash') {
      if (/<ContentProtection\b/i.test(sample)) return true;
    }
    return false;
  }

  function classifySample(url, textSample) {
    if (!isHttpUrl(url) || typeof textSample !== 'string') return;
    const head = textSample.slice(0, 4096).trimStart();
    let kind = '';
    if (head.startsWith('#EXTM3U')) {
      kind = 'hls';
    } else if (head.startsWith('<MPD') || (head.startsWith('<?xml') && /<MPD[\s>]/i.test(head))) {
      kind = 'dash';
    }
    if (!kind) return;

    const drm = detectManifestDrm(kind, textSample.slice(0, 16384));
    if (!rememberUrl(`${kind}|${drm ? 1 : 0}|${url}`)) return;

    postHint('ruvitube-media-hint-v1', {
      url,
      kind,
      drm,
      title: document.title || ''
    });
  }

  function decodeHead(buf) {
    try {
      const view = buf instanceof ArrayBuffer
        ? new Uint8Array(buf, 0, Math.min(buf.byteLength, 16384))
        : (ArrayBuffer.isView(buf) ? new Uint8Array(buf.buffer, buf.byteOffset, Math.min(buf.byteLength, 16384)) : null);
      if (!view || view.byteLength < 4) return '';
      return new TextDecoder('utf-8', { fatal: false }).decode(view);
    } catch (_) {
      return '';
    }
  }

  // Passive Response.prototype hooks
  if (typeof Response === 'function' && Response.prototype) {
    const origText = Response.prototype.text;
    if (typeof origText === 'function') {
      Response.prototype.text = function ruvitubeResponseText() {
        const resUrl = this && this.url ? String(this.url) : '';
        const promise = origText.apply(this, arguments);
        if (isHttpUrl(resUrl)) {
          promise.then(txt => classifySample(resUrl, txt)).catch(() => {});
        }
        return promise;
      };
    }

    const origArrayBuffer = Response.prototype.arrayBuffer;
    if (typeof origArrayBuffer === 'function') {
      Response.prototype.arrayBuffer = function ruvitubeResponseArrayBuffer() {
        const resUrl = this && this.url ? String(this.url) : '';
        const promise = origArrayBuffer.apply(this, arguments);
        if (isHttpUrl(resUrl)) {
          promise.then(buf => classifySample(resUrl, decodeHead(buf))).catch(() => {});
        }
        return promise;
      };
    }
  }

  // Passive XMLHttpRequest hook
  if (typeof XMLHttpRequest === 'function' && XMLHttpRequest.prototype) {
    const origOpen = XMLHttpRequest.prototype.open;
    const origSend = XMLHttpRequest.prototype.send;
    const xhrUrls = new WeakMap();

    XMLHttpRequest.prototype.open = function ruvitubeXhrOpen(method, url) {
      try {
        const abs = new URL(String(url || ''), location.href).href;
        xhrUrls.set(this, abs);
      } catch (_) {}
      return origOpen.apply(this, arguments);
    };

    XMLHttpRequest.prototype.send = function ruvitubeXhrSend() {
      try {
        this.addEventListener('load', () => {
          try {
            const finalUrl = isHttpUrl(this.responseURL) ? this.responseURL : (xhrUrls.get(this) || '');
            if (!isHttpUrl(finalUrl)) return;
            if (!this.responseType || this.responseType === 'text') {
              classifySample(finalUrl, typeof this.responseText === 'string' ? this.responseText : '');
            } else if (this.responseType === 'arraybuffer' && this.response) {
              classifySample(finalUrl, decodeHead(this.response));
            }
          } catch (_) {}
        }, { passive: true });
      } catch (_) {}
      return origSend.apply(this, arguments);
    };
  }

  // Passive EME DRM detection (non-circumvention guard)
  if (typeof HTMLMediaElement === 'function' && HTMLMediaElement.prototype && typeof HTMLMediaElement.prototype.setMediaKeys === 'function') {
    const origSetMediaKeys = HTMLMediaElement.prototype.setMediaKeys;
    HTMLMediaElement.prototype.setMediaKeys = function ruvitubeSetMediaKeys(mediaKeys) {
      if (mediaKeys) {
        const mediaSrc = String(this.currentSrc || this.src || '');
        postHint('ruvitube-drm-hint-v1', {
          url: isHttpUrl(mediaSrc) ? mediaSrc : '',
          pageUrl: location.href,
          drm: true
        });
      }
      return origSetMediaKeys.apply(this, arguments);
    };
  }
})();
