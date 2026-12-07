/**
 * RuviTube MV3 + NativeHost Real-Chromium Black-Box E2E Acceptance Suite
 *
 * Tests against SPEC.md (§6, §7.3, §9.2):
 *  1. Unpacked MV3 extension loads cleanly in real Chromium with ID npbogohemcamnnhpmbnialffkfkbeimn.
 *  2. NativeHost.exe (via silent @echo off .cmd wrapper + temporary HKCU Chrome & Chromium
 *     NativeMessagingHosts entries, backed up & restored in finally) reports connected host status.
 *  3. General media detection (MP4, WAV/M4A, HLS .m3u8+.ts, VTT subtitle) + download & magic bytes.
 *  4. YouTube flow UI controls (mode switch, probe-btn, quality-select, format-select,
 *     jobs-concurrency-select, download-btn handoff) + manual URL drawer download.
 *  5. 3 consecutive back-to-back downloads triggered rapidly without waiting between clicks.
 *  6. Mid-flight cancel (job-cancel) & DRM (HTMLMediaElement.setMediaKeys) warning guard.
 */

import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import { createRequire } from 'node:module';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..', '..');
const EXTENSION_DIR = path.resolve(REPO_ROOT, 'ruvitube', 'extension');
const NATIVE_HOST_EXE = path.resolve(REPO_ROOT, 'ruvitube', 'bin', 'NativeHost.exe');
const EXPECTED_EXTENSION_ID = 'npbogohemcamnnhpmbnialffkfkbeimn';
const NATIVE_HOST_NAME = 'com.ruvitube.nativehost';

const REG_KEYS = [
  `HKCU\\Software\\Google\\Chrome\\NativeMessagingHosts\\${NATIVE_HOST_NAME}`,
  `HKCU\\Software\\Chromium\\NativeMessagingHosts\\${NATIVE_HOST_NAME}`,
];

function loadPlaywright() {
  const require = createRequire(import.meta.url);
  const candidates = [
    'C:\\Users\\BT\\node_modules\\playwright-core',
    'playwright-core',
  ];
  for (const id of candidates) {
    try {
      return require(id);
    } catch {
      // try next candidate
    }
  }
  throw new Error('Could not resolve playwright-core from C:\\Users\\BT\\node_modules\\playwright-core or node_modules.');
}

// ============================================================================
// Synthetic Binary Media Fixture Builders (Zero External Tools)
// ============================================================================

function wrapMp4Box(tag, body) {
  const buf = Buffer.alloc(8 + body.length);
  buf.writeUInt32BE(8 + body.length, 0);
  buf.write(tag, 4, 4, 'ascii');
  body.copy(buf, 8);
  return buf;
}

function buildMvhd(timescale, duration, nextTrackId) {
  const b = Buffer.alloc(100);
  b.writeUInt32BE(timescale, 12);
  b.writeUInt32BE(duration, 16);
  b.writeUInt32BE(0x00010000, 20);
  b.writeUInt16BE(0x0100, 24);
  b.writeUInt32BE(0x00010000, 36);
  b.writeUInt32BE(0x00010000, 52);
  b.writeUInt32BE(0x40000000, 68);
  b.writeUInt32BE(nextTrackId, 96);
  return wrapMp4Box('mvhd', b);
}

function buildTkhd(trackId, duration, width, height, isAudio) {
  const b = Buffer.alloc(84);
  b[3] = 0x07;
  b.writeUInt32BE(trackId, 12);
  b.writeUInt32BE(duration, 20);
  if (isAudio) b.writeUInt16BE(0x0100, 36);
  b.writeUInt32BE(0x00010000, 40);
  b.writeUInt32BE(0x00010000, 56);
  b.writeUInt32BE(0x40000000, 72);
  b.writeUInt32BE((width << 16) >>> 0, 76);
  b.writeUInt32BE((height << 16) >>> 0, 80);
  return wrapMp4Box('tkhd', b);
}

function buildMdhd(timescale, duration) {
  const b = Buffer.alloc(24);
  b.writeUInt32BE(timescale, 12);
  b.writeUInt32BE(duration, 16);
  b.writeUInt16BE(0x55c4, 20);
  return wrapMp4Box('mdhd', b);
}

function buildHdlr(handlerType, name) {
  const nameBuf = Buffer.from(`${name}\0`, 'ascii');
  const b = Buffer.alloc(24 + nameBuf.length);
  b.write(handlerType, 8, 4, 'ascii');
  nameBuf.copy(b, 24);
  return wrapMp4Box('hdlr', b);
}

function buildDinf() {
  const urlBox = wrapMp4Box('url ', Buffer.from([0, 0, 0, 1]));
  const drefBody = Buffer.alloc(8 + urlBox.length);
  drefBody.writeUInt32BE(1, 4);
  urlBox.copy(drefBody, 8);
  return wrapMp4Box('dinf', wrapMp4Box('dref', drefBody));
}

function buildStbl(stsd, duration, sampleSize, chunkOffset) {
  const stts = Buffer.alloc(16);
  stts.writeUInt32BE(1, 4);
  stts.writeUInt32BE(1, 8);
  stts.writeUInt32BE(duration, 12);

  const stsc = Buffer.alloc(20);
  stsc.writeUInt32BE(1, 4);
  stsc.writeUInt32BE(1, 8);
  stsc.writeUInt32BE(1, 12);
  stsc.writeUInt32BE(1, 16);

  const stsz = Buffer.alloc(12);
  stsz.writeUInt32BE(sampleSize, 4);
  stsz.writeUInt32BE(1, 8);

  const stss = Buffer.alloc(12);
  stss.writeUInt32BE(1, 4);
  stss.writeUInt32BE(1, 8);

  const stco = Buffer.alloc(12);
  stco.writeUInt32BE(1, 4);
  stco.writeUInt32BE(chunkOffset >>> 0, 8);

  return wrapMp4Box(
    'stbl',
    Buffer.concat([
      stsd,
      wrapMp4Box('stts', stts),
      wrapMp4Box('stsc', stsc),
      wrapMp4Box('stsz', stsz),
      wrapMp4Box('stss', stss),
      wrapMp4Box('stco', stco),
    ]),
  );
}

function buildVideoTrak(trackId, timescale, duration, width, height, sampleSize, chunkOffset) {
  const entry = Buffer.alloc(78);
  entry.writeUInt16BE(1, 6);
  entry.writeUInt16BE(width, 24);
  entry.writeUInt16BE(height, 26);
  entry.writeUInt32BE(0x00480000, 28);
  entry.writeUInt32BE(0x00480000, 32);
  entry.writeUInt16BE(1, 40);
  entry.writeUInt16BE(24, 74);
  entry.writeUInt16BE(0xffff, 76);

  const sampleEntry = wrapMp4Box('avc1', entry);
  const stsdBody = Buffer.alloc(8 + sampleEntry.length);
  stsdBody.writeUInt32BE(1, 4);
  sampleEntry.copy(stsdBody, 8);
  const stsd = wrapMp4Box('stsd', stsdBody);

  const vmhd = wrapMp4Box('vmhd', Buffer.from([0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]));
  const minf = wrapMp4Box(
    'minf',
    Buffer.concat([vmhd, buildDinf(), buildStbl(stsd, duration, sampleSize, chunkOffset)]),
  );
  const mdia = wrapMp4Box(
    'mdia',
    Buffer.concat([buildMdhd(timescale, duration), buildHdlr('vide', 'VideoHandler'), minf]),
  );
  return wrapMp4Box(
    'trak',
    Buffer.concat([buildTkhd(trackId, duration, width, height, false), mdia]),
  );
}

function buildAudioTrak(trackId, timescale, duration, sampleRate, channels, sampleSize, chunkOffset) {
  const entry = Buffer.alloc(28);
  entry.writeUInt16BE(1, 6);
  entry.writeUInt16BE(channels, 16);
  entry.writeUInt16BE(16, 18);
  entry.writeUInt32BE((sampleRate << 16) >>> 0, 24);

  const sampleEntry = wrapMp4Box('mp4a', entry);
  const stsdBody = Buffer.alloc(8 + sampleEntry.length);
  stsdBody.writeUInt32BE(1, 4);
  sampleEntry.copy(stsdBody, 8);
  const stsd = wrapMp4Box('stsd', stsdBody);

  const smhd = wrapMp4Box('smhd', Buffer.alloc(8));
  const minf = wrapMp4Box(
    'minf',
    Buffer.concat([smhd, buildDinf(), buildStbl(stsd, duration, sampleSize, chunkOffset)]),
  );
  const mdia = wrapMp4Box(
    'mdia',
    Buffer.concat([buildMdhd(timescale, duration), buildHdlr('soun', 'SoundHandler'), minf]),
  );
  return wrapMp4Box('trak', Buffer.concat([buildTkhd(trackId, duration, 0, 0, true), mdia]));
}

function buildValidMp4Buffer({ payloadSize = 80 * 1024, audioOnly = false } = {}) {
  const ftypBody = Buffer.alloc(24);
  ftypBody.write(audioOnly ? 'M4A ' : 'isom', 0, 4, 'ascii');
  ftypBody.writeUInt32BE(512, 4);
  ftypBody.write('isomiso2avc1mp41', 8, 16, 'ascii');
  const ftyp = wrapMp4Box('ftyp', ftypBody);

  const payload = Buffer.alloc(payloadSize, 0x2a);
  Buffer.from('RUVITUBE_E2E_MP4_PAYLOAD').copy(payload, 0);

  const timescale = 1000;
  const duration = 4000;

  const makeMoov = (offset) => {
    const traks = [];
    let tid = 1;
    if (!audioOnly) {
      traks.push(buildVideoTrak(tid++, timescale, duration, 1280, 720, payload.length, offset));
    }
    traks.push(buildAudioTrak(tid++, timescale, duration, 48000, 2, payload.length, offset));
    return wrapMp4Box('moov', Buffer.concat([buildMvhd(timescale, duration, tid), ...traks]));
  };

  const dummyMoov = makeMoov(0);
  const trueOffset = ftyp.length + dummyMoov.length + 8;
  const finalMoov = makeMoov(trueOffset);
  const mdat = wrapMp4Box('mdat', payload);
  return Buffer.concat([ftyp, finalMoov, mdat]);
}

function buildValidWavBuffer({ sampleRate = 44100, channels = 2, durationSec = 0.6, freqHz = 440 } = {}) {
  const totalFrames = Math.round(sampleRate * durationSec);
  const dataBytes = totalFrames * channels * 2;
  const blockAlign = channels * 2;
  const byteRate = sampleRate * blockAlign;

  const buf = Buffer.alloc(44 + dataBytes);
  buf.write('RIFF', 0, 4, 'ascii');
  buf.writeUInt32LE(36 + dataBytes, 4);
  buf.write('WAVE', 8, 4, 'ascii');
  buf.write('fmt ', 12, 4, 'ascii');
  buf.writeUInt32LE(16, 16);
  buf.writeUInt16LE(1, 20); // PCM
  buf.writeUInt16LE(channels, 22);
  buf.writeUInt32LE(sampleRate, 24);
  buf.writeUInt32LE(byteRate, 28);
  buf.writeUInt16LE(blockAlign, 32);
  buf.writeUInt16LE(16, 34);
  buf.write('data', 36, 4, 'ascii');
  buf.writeUInt32LE(dataBytes, 40);

  let offset = 44;
  for (let i = 0; i < totalFrames; i += 1) {
    const t = i / sampleRate;
    const sample = Math.round(Math.sin(2 * Math.PI * freqHz * t) * 0.4 * 32767);
    for (let c = 0; c < channels; c += 1) {
      buf.writeInt16LE(sample, offset);
      offset += 2;
    }
  }
  return buf;
}

function buildValidMpegTsBuffer(packetCount = 32) {
  const pktSize = 188;
  const buf = Buffer.alloc(packetCount * pktSize, 0xff);

  // Packet 0: PAT (PID 0x0000)
  {
    const p = buf.subarray(0, pktSize);
    p[0] = 0x47;
    p[1] = 0x40;
    p[2] = 0x00;
    p[3] = 0x10;
    p[4] = 0x00; // pointer_field
    p[5] = 0x00; // table_id PAT
    p[6] = 0xb0;
    p[7] = 0x0d; // section_length = 13
    p[8] = 0x00;
    p[9] = 0x01; // transport_stream_id
    p[10] = 0xc1;
    p[11] = 0x00;
    p[12] = 0x00;
    p[13] = 0x00;
    p[14] = 0x01; // program 1
    p[15] = 0xf0;
    p[16] = 0x00; // PMT PID 0x1000
  }

  // Packet 1: PMT (PID 0x1000)
  {
    const p = buf.subarray(pktSize, 2 * pktSize);
    p[0] = 0x47;
    p[1] = 0x50;
    p[2] = 0x00;
    p[3] = 0x10;
    p[4] = 0x00;
    p[5] = 0x02; // table_id PMT
    p[6] = 0xb0;
    p[7] = 0x12; // section_length = 18
    p[8] = 0x00;
    p[9] = 0x01; // program_number 1
    p[10] = 0xc1;
    p[11] = 0x00;
    p[12] = 0x00;
    p[13] = 0xe1;
    p[14] = 0x00; // PCR PID 0x0100
    p[15] = 0xf0;
    p[16] = 0x00;
    p[17] = 0x1b; // H.264 stream
    p[18] = 0xe1;
    p[19] = 0x00; // PID 0x0100
    p[20] = 0xf0;
    p[21] = 0x00;
  }

  // Remaining packets: PES video payload (PID 0x0100)
  for (let i = 2; i < packetCount; i += 1) {
    const p = buf.subarray(i * pktSize, (i + 1) * pktSize);
    p[0] = 0x47;
    p[1] = i === 2 ? 0x41 : 0x01;
    p[2] = 0x00;
    p[3] = 0x10 | ((i - 2) & 0x0f);
    if (i === 2) {
      // PES header: 00 00 01 E0
      p[4] = 0x00;
      p[5] = 0x00;
      p[6] = 0x01;
      p[7] = 0xe0;
      p[8] = 0x00;
      p[9] = 0x00;
      p[10] = 0x80;
      p[11] = 0x00;
      p[12] = 0x00;
      p.fill(0x11, 13);
    } else {
      p.fill(0x22, 4);
    }
  }
  return buf;
}

// ============================================================================
// Windows Registry Backup & Restore Helpers
// ============================================================================

function readRegDefaultValue(keyPath) {
  try {
    const out = execFileSync('reg.exe', ['query', keyPath, '/ve'], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    const match = /\(Default\)\s+REG_\w+\s+(.*)$/m.exec(out);
    return { existed: true, defaultValue: match ? match[1].trim() : null };
  } catch {
    return { existed: false, defaultValue: null };
  }
}

function writeRegDefaultValue(keyPath, value) {
  execFileSync('reg.exe', ['add', keyPath, '/ve', '/t', 'REG_SZ', '/d', value, '/f'], {
    stdio: ['ignore', 'pipe', 'pipe'],
  });
}

function restoreRegKey(keyPath, backup) {
  try {
    if (backup.existed) {
      if (backup.defaultValue !== null) {
        writeRegDefaultValue(keyPath, backup.defaultValue);
      } else {
        execFileSync('reg.exe', ['delete', keyPath, '/ve', '/f'], {
          stdio: ['ignore', 'pipe', 'pipe'],
        });
      }
    } else {
      execFileSync('reg.exe', ['delete', keyPath, '/f'], {
        stdio: ['ignore', 'pipe', 'pipe'],
      });
    }
  } catch {
    // best-effort cleanup
  }
}

// ============================================================================
// Local Synthetic HTTP Media Server
// ============================================================================

function startFixtureServer() {
  const mp4Bytes = buildValidMp4Buffer({ payloadSize: 80 * 1024, audioOnly: false });
  const m4aBytes = buildValidMp4Buffer({ payloadSize: 40 * 1024, audioOnly: true });
  const slowMp4Bytes = buildValidMp4Buffer({ payloadSize: 512 * 1024, audioOnly: false });
  const wavBytes = buildValidWavBuffer({ sampleRate: 44100, channels: 2, durationSec: 0.6 });
  const tsSeg0 = buildValidMpegTsBuffer(36);
  const tsSeg1 = buildValidMpegTsBuffer(36);
  const vttBytes = Buffer.from(
    'WEBVTT\n\n00:00:00.000 --> 00:00:02.500\nRuviTube E2E Subtitle Cue\n',
    'utf8',
  );
  const m3u8Text = [
    '#EXTM3U',
    '#EXT-X-VERSION:3',
    '#EXT-X-TARGETDURATION:4',
    '#EXT-X-MEDIA-SEQUENCE:0',
    '#EXTINF:4.0,',
    'seg0.ts',
    '#EXTINF:4.0,',
    'seg1.ts',
    '#EXT-X-ENDLIST',
    '',
  ].join('\n');

  const serveBytesWithRange = (req, res, buf, contentType) => {
    const range = req.headers.range;
    if (range) {
      const m = /^bytes=(\d+)-(\d*)$/.exec(range);
      if (m) {
        const start = Number(m[1]);
        const end = m[2] ? Math.min(buf.length - 1, Number(m[2])) : buf.length - 1;
        if (start <= end && start < buf.length) {
          res.writeHead(206, {
            'Content-Type': contentType,
            'Content-Length': String(end - start + 1),
            'Content-Range': `bytes ${start}-${end}/${buf.length}`,
            'Accept-Ranges': 'bytes',
          });
          res.end(buf.subarray(start, end + 1));
          return;
        }
      }
    }
    res.writeHead(200, {
      'Content-Type': contentType,
      'Content-Length': String(buf.length),
      'Accept-Ranges': 'bytes',
    });
    res.end(buf);
  };

  const timers = new Set();

  const server = http.createServer((req, res) => {
    const reqUrl = new URL(req.url || '/', 'http://127.0.0.1');
    const p = reqUrl.pathname;

    if (p === '/pages/general-media.html') {
      const html = `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>RuviTube E2E General Media</title></head>
<body>
  <h1>General Media Fixture</h1>
  <video id="vid" controls muted playsinline preload="auto" src="/media/sample.mp4">
    <track kind="subtitles" srclang="en" label="English" default src="/media/captions.vtt">
  </video>
  <audio id="aud" controls preload="auto" src="/media/tone.wav"></audio>
  <audio id="m4a" controls preload="auto" src="/media/track.m4a"></audio>
  <script>
    fetch('/media/stream.m3u8').then(r => r.text()).catch(() => {});
    fetch('/media/captions.vtt').then(r => r.text()).catch(() => {});
  </script>
</body>
</html>`;
      res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
      res.end(html);
      return;
    }

    if (p === '/pages/drm-eme.html') {
      const html = `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>RuviTube E2E Protection Page</title></head>
<body>
  <video id="drmVid" controls preload="auto" src="/media/sample.mp4"></video>
  <script>
    (async () => {
      const v = document.getElementById('drmVid');
      let setKeysOk = false;
      try {
        if (navigator.requestMediaKeySystemAccess) {
          const access = await navigator.requestMediaKeySystemAccess('org.w3.clearkey', [{
            initDataTypes: ['cenc'],
            videoCapabilities: [{ contentType: 'video/mp4; codecs="avc1.42E01E"' }]
          }]);
          const keys = await access.createMediaKeys();
          await v.setMediaKeys(keys);
          setKeysOk = true;
        }
      } catch (_) {}
      try {
        await fetch('/media/drm-encrypted.m3u8').then(r => r.text());
      } catch (_) {}
      window.__drmSetKeysOk = setKeysOk;
      window.__drmInvoked = true;
    })();
  </script>
</body>
</html>`;
      res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
      res.end(html);
      return;
    }

    if (p === '/media/drm-encrypted.m3u8') {
      const drmM3u8 = Buffer.from([
        '#EXTM3U',
        '#EXT-X-VERSION:3',
        '#EXT-X-TARGETDURATION:4',
        '#EXT-X-KEY:METHOD=AES-128,URI="http://127.0.0.1/key.bin"',
        '#EXTINF:4.0,',
        'seg0.ts',
        '#EXT-X-ENDLIST',
        '',
      ].join('\n'), 'utf8');
      res.writeHead(200, {
        'Content-Type': 'application/vnd.apple.mpegurl',
        'Content-Length': String(drmM3u8.length),
      });
      res.end(drmM3u8);
      return;
    }

    if (p === '/media/sample.mp4' || p === '/media/batch-video.mp4') {
      serveBytesWithRange(req, res, mp4Bytes, 'video/mp4');
      return;
    }

    if (p === '/media/slow-cancel.mp4') {
      // Do not advertise Accept-Ranges or send chunked slow body so cancel reliably catches it mid-flight
      res.writeHead(200, {
        'Content-Type': 'video/mp4',
        'Content-Length': String(slowMp4Bytes.length),
      });
      const chunkSize = 32 * 1024;
      let offset = 0;
      const sendNext = () => {
        if (res.destroyed || res.writableEnded) return;
        const end = Math.min(slowMp4Bytes.length, offset + chunkSize);
        res.write(slowMp4Bytes.subarray(offset, end));
        offset = end;
        if (offset >= slowMp4Bytes.length) {
          res.end();
        } else {
          const t = setTimeout(sendNext, 250);
          timers.add(t);
          t.unref();
        }
      };
      sendNext();
      return;
    }

    if (p === '/media/tone.wav' || p === '/media/batch-audio.wav') {
      serveBytesWithRange(req, res, wavBytes, 'audio/wav');
      return;
    }

    if (p === '/media/track.m4a') {
      serveBytesWithRange(req, res, m4aBytes, 'audio/mp4');
      return;
    }

    if (p === '/media/stream.m3u8') {
      const body = Buffer.from(m3u8Text, 'utf8');
      res.writeHead(200, {
        'Content-Type': 'application/vnd.apple.mpegurl',
        'Content-Length': String(body.length),
      });
      res.end(body);
      return;
    }

    if (p === '/media/seg0.ts') {
      serveBytesWithRange(req, res, tsSeg0, 'video/mp2t');
      return;
    }

    if (p === '/media/seg1.ts') {
      serveBytesWithRange(req, res, tsSeg1, 'video/mp2t');
      return;
    }

    if (p === '/media/captions.vtt') {
      res.writeHead(200, {
        'Content-Type': 'text/vtt; charset=utf-8',
        'Content-Length': String(vttBytes.length),
      });
      res.end(vttBytes);
      return;
    }

    res.writeHead(404, { 'Content-Type': 'text/plain' });
    res.end('Not found');
  });

  server.on('close', () => {
    for (const t of timers) clearTimeout(t);
    timers.clear();
  });

  return new Promise((resolve, reject) => {
    server.on('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const addr = server.address();
      resolve({
        server,
        baseUrl: `http://127.0.0.1:${addr.port}`,
      });
    });
  });
}

// ============================================================================
// Assertion & Magic-Byte Helpers
// ============================================================================

function listFiles(dir) {
  if (!fs.existsSync(dir)) return [];
  return fs
    .readdirSync(dir, { withFileTypes: true })
    .filter((d) => d.isFile())
    .map((d) => path.join(dir, d.name));
}

function verifyMagicBytes(filePath, expectedKind) {
  const buf = fs.readFileSync(filePath);
  assert.ok(buf.length > 0, `Expected non-empty downloaded file: ${filePath}`);

  if (expectedKind === 'mp4' || expectedKind === 'm4a') {
    assert.ok(buf.length >= 16, `Expected >=16 bytes for ${expectedKind}, got ${buf.length}`);
    assert.equal(buf.subarray(4, 8).toString('ascii'), 'ftyp', `Expected ISO-BMFF ftyp box in ${filePath}`);
    return;
  }
  if (expectedKind === 'mp3') {
    assert.ok(buf.length > 256, `Expected non-trivial MP3 size, got ${buf.length}`);
    const isId3 = buf.subarray(0, 3).toString('ascii') === 'ID3';
    const isMpegSync = buf[0] === 0xff && (buf[1] & 0xe0) === 0xe0;
    assert.ok(isId3 || isMpegSync, `Expected ID3 or MPEG sync magic bytes in ${filePath}`);
    return;
  }
  if (expectedKind === 'wav') {
    assert.equal(buf.subarray(0, 4).toString('ascii'), 'RIFF', `Expected RIFF header in ${filePath}`);
    assert.equal(buf.subarray(8, 12).toString('ascii'), 'WAVE', `Expected WAVE header in ${filePath}`);
    return;
  }
  if (expectedKind === 'ts') {
    assert.ok(buf.length >= 188, `Expected >=188 bytes for MPEG-TS, got ${buf.length}`);
    assert.equal(buf[0], 0x47, `Expected MPEG-TS 0x47 sync byte at offset 0 in ${filePath}`);
    if (buf.length >= 189) {
      assert.equal(buf[188], 0x47, `Expected MPEG-TS 0x47 sync byte at stride 188 in ${filePath}`);
    }
    return;
  }
  if (expectedKind === 'vtt') {
    const text = buf.toString('utf8');
    assert.ok(text.startsWith('WEBVTT'), `Expected WEBVTT header in ${filePath}`);
  }
}

async function getJobSnapshot(popupPage) {
  return popupPage.evaluate(async () => {
    const res = await chrome.runtime.sendMessage({ action: 'get_jobs' });
    return res && res.ok ? res.jobs || [] : [];
  });
}

async function snapshotJobIds(popupPage) {
  const jobs = await getJobSnapshot(popupPage);
  return new Set(jobs.map((j) => j.jobId));
}

async function waitForNewJobsTerminal(popupPage, knownIds, expectedCount, timeoutMs = 45000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const jobs = await getJobSnapshot(popupPage);
    const added = jobs.filter((j) => !knownIds.has(j.jobId));
    if (
      added.length >= expectedCount &&
      added.slice(0, expectedCount).every((j) => j.state === 'done' || j.state === 'failed')
    ) {
      return added.slice(0, expectedCount);
    }
    await popupPage.waitForTimeout(250);
  }
  const snapshot = await getJobSnapshot(popupPage);
  throw new Error(
    `Timed out waiting for ${expectedCount} new terminal jobs. Snapshot: ${JSON.stringify(snapshot)}`,
  );
}

async function getTabIdByUrlPrefix(sw, prefix) {
  const tabId = await sw.evaluate(async (p) => {
    const tabs = await chrome.tabs.query({});
    const hit = tabs.find((t) => t.url && t.url.startsWith(p));
    return hit ? hit.id : null;
  }, prefix);
  assert.ok(tabId !== null, `Could not resolve Chrome tabId for prefix: ${prefix}`);
  return tabId;
}

async function openPopupForTab(context, extId, tabId, runtimeErrors) {
  const popup = await context.newPage();
  popup.on('pageerror', (err) => runtimeErrors.push(`popup pageerror: ${err.message}`));
  await popup.goto(`chrome-extension://${extId}/popup.html?tabId=${tabId}`, {
    waitUntil: 'domcontentloaded',
  });
  await popup.locator('[data-testid="host-status"]').waitFor({ state: 'visible', timeout: 10000 });
  return popup;
}

async function selectFormatIfPresent(container, optionMatcher) {
  const selects = container.locator('select');
  const count = await selects.count();
  for (let i = 0; i < count; i += 1) {
    const sel = selects.nth(i);
    const options = await sel.locator('option').evaluateAll((opts) =>
      opts.map((o) => ({ value: o.value, text: (o.textContent || '').trim() })),
    );
    const hit = options.find((o) => optionMatcher.test(o.value) || optionMatcher.test(o.text));
    if (hit) {
      await sel.selectOption(hit.value);
      return hit.value;
    }
  }
  return null;
}

// ============================================================================
// Main E2E Test Runner
// ============================================================================

async function run() {
  assert.ok(fs.existsSync(EXTENSION_DIR), `Missing extension directory: ${EXTENSION_DIR}`);
  assert.ok(
    fs.existsSync(NATIVE_HOST_EXE),
    `Missing compiled NativeHost.exe at ${NATIVE_HOST_EXE} (build & sync ruvitube/bin first)`,
  );

  const { chromium } = loadPlaywright();

  const tempRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'ruvitube-e2e-'));
  const userDataDir = path.join(tempRoot, 'chrome-profile');
  const downloadsDir = path.join(tempRoot, 'downloads');
  const stagingDir = path.join(tempRoot, 'staging');
  fs.mkdirSync(userDataDir, { recursive: true });
  fs.mkdirSync(downloadsDir, { recursive: true });
  fs.mkdirSync(stagingDir, { recursive: true });

  const cmdWrapperPath = path.join(tempRoot, 'ruvi-native-host-e2e.cmd');
  const cmdContents = [
    '@echo off',
    'set "RUVI_NATIVE_HOST_ALLOW_LOCAL=1"',
    `set "RUVI_NATIVE_HOST_DOWNLOAD_DIR=${downloadsDir}"`,
    `set "RUVI_NATIVE_HOST_STAGING_DIR=${stagingDir}"`,
    `"${NATIVE_HOST_EXE}"`,
    '',
  ].join('\r\n');
  fs.writeFileSync(cmdWrapperPath, cmdContents, 'ascii');

  const nativeManifestPath = path.join(tempRoot, `${NATIVE_HOST_NAME}.json`);
  fs.writeFileSync(
    nativeManifestPath,
    JSON.stringify(
      {
        name: NATIVE_HOST_NAME,
        description: 'RuviTube E2E Native Host',
        path: cmdWrapperPath,
        type: 'stdio',
        allowed_origins: [`chrome-extension://${EXPECTED_EXTENSION_ID}/`],
      },
      null,
      2,
    ),
    'utf8',
  );

  const regBackups = new Map();
  for (const key of REG_KEYS) {
    regBackups.set(key, readRegDefaultValue(key));
  }

  let serverHandle = null;
  let context = null;
  const runtimeErrors = [];

  try {
    for (const key of REG_KEYS) {
      writeRegDefaultValue(key, nativeManifestPath);
    }

    serverHandle = await startFixtureServer();
    const { baseUrl } = serverHandle;
    console.log(`[e2e] Fixture server listening at ${baseUrl}`);

    const headless = process.env.RUVI_E2E_HEADLESS !== '0';
    context = await chromium.launchPersistentContext(userDataDir, {
      channel: 'chromium',
      headless,
      args: [
        `--disable-extensions-except=${EXTENSION_DIR}`,
        `--load-extension=${EXTENSION_DIR}`,
        '--no-first-run',
        '--no-default-browser-check',
      ],
    });

    // Block external GitHub update checks / telemetry at browser level too
    await context.route(/^https:\/\/(api\.github\.com|raw\.githubusercontent\.com)\//, (route) =>
      route.fulfill({ status: 204, body: '' }),
    );

    // ------------------------------------------------------------------------
    // 1. Verify MV3 Service Worker & Extension ID & Disable Update Check
    // ------------------------------------------------------------------------
    let [sw] = context.serviceWorkers();
    if (!sw) {
      sw = await context.waitForEvent('serviceworker', { timeout: 15000 });
    }
    sw.on('pageerror', (err) => runtimeErrors.push(`sw pageerror: ${err.message}`));

    const swUrl = sw.url();
    assert.ok(
      swUrl.startsWith(`chrome-extension://${EXPECTED_EXTENSION_ID}/`),
      `Unexpected extension service worker URL: ${swUrl}`,
    );

    const manifestMeta = await sw.evaluate(async () => {
      await chrome.storage.local.set({ 'ruvitube.disableUpdateCheck': true });
      const m = chrome.runtime.getManifest();
      return { manifestVersion: m.manifest_version, version: m.version, name: m.name };
    });
    assert.equal(manifestMeta.manifestVersion, 3, 'Expected MV3 manifest_version');
    console.log(`[e2e] Loaded extension ${manifestMeta.name} v${manifestMeta.version} (${EXPECTED_EXTENSION_ID})`);

    // ------------------------------------------------------------------------
    // 2. Host Status + General Media Active-Tab Detection & Download
    // ------------------------------------------------------------------------
    const mediaTab = await context.newPage();
    mediaTab.on('pageerror', (err) => runtimeErrors.push(`mediaTab pageerror: ${err.message}`));
    await mediaTab.goto(`${baseUrl}/pages/general-media.html`, { waitUntil: 'networkidle' });
    await mediaTab.waitForTimeout(500);

    const mediaTabId = await getTabIdByUrlPrefix(sw, `${baseUrl}/pages/general-media.html`);
    const popup = await openPopupForTab(context, EXPECTED_EXTENSION_ID, mediaTabId, runtimeErrors);

    // 2a. Verify Host Status Pill reports connected NativeHost (2.2.0 / ruvid+ruvic-rust)
    await popup.waitForFunction(
      () => {
        const el = document.querySelector('[data-testid="host-status"]');
        const txt = (el?.textContent || '').trim();
        return /2\.2\.0|ruvid\+ruvic-rust|bağlı|connected|hazır/i.test(txt) && !/kurulmamış|hata|error/i.test(txt);
      },
      null,
      { timeout: 10000 },
    );
    const hostStatusText = (await popup.locator('[data-testid="host-status"]').textContent())?.trim();
    console.log(`[e2e] Host status pill: ${hostStatusText}`);

    // 2b. Verify General Media tab-media-list detects MP4, WAV/M4A, HLS, and VTT
    const mediaList = popup.locator('[data-testid="tab-media-list"]');
    await mediaList.waitFor({ state: 'visible', timeout: 10000 });
    await popup.waitForFunction(
      () => document.querySelectorAll('[data-testid="media-item"]').length >= 3,
      null,
      { timeout: 10000 },
    );
    assert.equal(
      await popup.locator('[data-testid="drm-banner"]').isVisible(),
      false,
      'Expected [data-testid="drm-banner"] hidden on clean non-DRM general media page',
    );

    const itemTexts = await popup.locator('[data-testid="media-item"]').allTextContents();
    console.log(`[e2e] Detected general media items (${itemTexts.length}):`, itemTexts);
    assert.ok(itemTexts.some((t) => /MP4|sample\.mp4/i.test(t)), 'Expected MP4 item in tab-media-list');
    assert.ok(itemTexts.some((t) => /HLS|m3u8/i.test(t)), 'Expected HLS item in tab-media-list');
    assert.ok(itemTexts.some((t) => /WAV|M4A|tone\.wav|track\.m4a/i.test(t)), 'Expected audio item in tab-media-list');

    // 2c. Download detected MP4 (Original) & verify 100% Tamamlandı + ftyp magic bytes
    const beforeGeneralFiles = new Set(listFiles(downloadsDir));
    const beforeGeneralIds = await snapshotJobIds(popup);
    const mp4Row = popup.locator('[data-testid="media-item"]').filter({ hasText: /sample\.mp4/i }).first();
    const selectedMp4Orig = await selectFormatIfPresent(mp4Row, /^(?:Original\|original|Original|Orijinal)$/i);
    assert.ok(selectedMp4Orig, 'Expected Original format option on sample.mp4 row');
    await mp4Row.locator('[data-testid="media-download-btn"], button:has-text("İndir"), button:has-text("Download")').first().click();

    const generalJobs = await waitForNewJobsTerminal(popup, beforeGeneralIds, 1);
    assert.equal(generalJobs[0].state, 'done', `Expected MP4 job done, got: ${JSON.stringify(generalJobs[0])}`);
    assert.equal(generalJobs[0].ok, true);
    assert.equal(Math.round(Number(generalJobs[0].percent)), 100);

    const jobCardText = await popup.locator('[data-testid="job-card"]').first().textContent();
    assert.match(jobCardText || '', /Tamamlandı|100%/i);

    const newGeneralFiles = listFiles(downloadsDir).filter((f) => !beforeGeneralFiles.has(f));
    assert.ok(newGeneralFiles.length >= 1, 'Expected downloaded MP4 file on disk');
    verifyMagicBytes(newGeneralFiles[0], 'mp4');
    console.log(`[e2e] Verified General Media MP4 download: ${path.basename(newGeneralFiles[0])}`);

    // 2d. Download WAV item converted to MP3 192k -> verify real MP3 magic bytes
    const beforeMp3Files = new Set(listFiles(downloadsDir));
    const beforeMp3Ids = await snapshotJobIds(popup);
    const wavRow = popup.locator('[data-testid="media-item"]').filter({ hasText: /tone\.wav/i }).first();
    const selectedMp3 = await selectFormatIfPresent(wavRow, /MP3.*192|192kbps/i);
    assert.ok(selectedMp3, 'Expected MP3 192k format option on WAV media item');
    await wavRow.locator('[data-testid="media-download-btn"], button:has-text("İndir"), button:has-text("Download")').first().click();

    const mp3Jobs = await waitForNewJobsTerminal(popup, beforeMp3Ids, 1);
    assert.equal(mp3Jobs[0].state, 'done', `Expected MP3 conversion job done, got: ${JSON.stringify(mp3Jobs[0])}`);
    assert.equal(mp3Jobs[0].ok, true);
    const newMp3Files = listFiles(downloadsDir).filter((f) => !beforeMp3Files.has(f));
    assert.ok(newMp3Files.length >= 1, 'Expected converted MP3 file on disk');
    verifyMagicBytes(newMp3Files[0], 'mp3');
    console.log(`[e2e] Verified General Media WAV -> MP3 conversion: ${path.basename(newMp3Files[0])}`);

    await popup.close();

    // ------------------------------------------------------------------------
    // 3. YouTube Mode UI Controls & Probe / Concurrency / Manual URL Handoff
    // ------------------------------------------------------------------------
    await context.route('https://www.youtube.com/**', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'text/html; charset=utf-8',
        body: `<!doctype html><html><head><title>RuviTube E2E Fixture Video - YouTube</title></head><body><div id="movie_player"></div></body></html>`,
      }),
    );

    const ytTab = await context.newPage();
    ytTab.on('pageerror', (err) => runtimeErrors.push(`ytTab pageerror: ${err.message}`));
    await ytTab.goto('https://www.youtube.com/watch?v=e2eMockVid1', { waitUntil: 'domcontentloaded' });
    const ytTabId = await getTabIdByUrlPrefix(sw, 'https://www.youtube.com/watch?v=e2eMockVid1');
    const ytPopup = await openPopupForTab(context, EXPECTED_EXTENSION_ID, ytTabId, runtimeErrors);

    await ytPopup.locator('[data-testid="probe-btn"]').waitFor({ state: 'visible', timeout: 10000 });
    await ytPopup.locator('[data-testid="quality-select"]').waitFor({ state: 'visible', timeout: 5000 });
    await ytPopup.locator('[data-testid="format-select"]').waitFor({ state: 'visible', timeout: 5000 });
    await ytPopup.locator('[data-testid="download-btn"]').waitFor({ state: 'visible', timeout: 5000 });

    // Concurrency selector (1|2|4|8|16)
    const concSelect = ytPopup.locator('[data-testid="jobs-concurrency-select"]');
    await concSelect.waitFor({ state: 'visible', timeout: 5000 });
    await concSelect.selectOption('8');
    assert.equal(await concSelect.inputValue(), '8');
    await concSelect.selectOption('4');

    // Mode switch: Video -> Audio (Ses) -> Video
    const audioModeBtn = ytPopup
      .locator('[data-testid="mode-audio"], button:has-text("Ses"), [role="tab"]:has-text("Ses")')
      .first();
    if ((await audioModeBtn.count()) > 0) {
      await audioModeBtn.click();
      await ytPopup.waitForTimeout(100);
      const audioFmtText = await ytPopup.locator('[data-testid="format-select"]').textContent();
      assert.match(audioFmtText || '', /MP3|M4A|OPUS|WAV/i);
    }

    const videoModeBtn = ytPopup
      .locator('[data-testid="mode-video"], button:has-text("Video"), [role="tab"]:has-text("Video")')
      .first();
    if ((await videoModeBtn.count()) > 0) {
      await videoModeBtn.click();
      await ytPopup.waitForTimeout(100);
    }

    // Trigger probe_btn (dispatches probe_media -> NativeHost probe) & download_btn (handoff)
    await ytPopup.locator('[data-testid="probe-btn"]').click();
    await ytPopup.waitForTimeout(300);

    await ytPopup.locator('[data-testid="download-btn"]').click();
    await ytPopup.locator('[data-testid="job-card"]').first().waitFor({ state: 'visible', timeout: 10000 });
    // Cancel the mock youtube.com job cleanly if still active so we don't depend on external YouTube network
    const ytCancel = ytPopup.locator('[data-testid="job-cancel"]').first();
    if (await ytCancel.isVisible().catch(() => false)) {
      await ytCancel.click();
      await ytPopup.waitForTimeout(300);
    }

    // Manual URL drawer end-to-end download via local fixture server
    const manualInput = ytPopup.locator('[data-testid="manual-url-input"]');
    if (!(await manualInput.isVisible().catch(() => false))) {
      const drawerToggle = ytPopup.locator('summary, button').filter({ hasText: /URL|Manuel|Manual/i }).first();
      if ((await drawerToggle.count()) > 0) await drawerToggle.click();
    }
    await manualInput.waitFor({ state: 'visible', timeout: 5000 });

    const beforeManualFiles = new Set(listFiles(downloadsDir));
    const beforeManualIds = await snapshotJobIds(ytPopup);
    await manualInput.fill(`${baseUrl}/media/captions.vtt`);
    const manualSelectWrap = ytPopup.locator('[data-testid="manual-format-select"]').locator('xpath=..');
    const selectedSub = await selectFormatIfPresent(manualSelectWrap, /^SUBTITLE\|original$|Altyazı|SUB/i);
    assert.ok(selectedSub, 'Expected SUBTITLE format option in manual URL drawer');
    await ytPopup.locator('[data-testid="manual-download-btn"]').click();

    const manualJobs = await waitForNewJobsTerminal(ytPopup, beforeManualIds, 1);
    assert.equal(manualJobs[0].state, 'done', `Expected manual URL job done, got: ${JSON.stringify(manualJobs[0])}`);
    assert.equal(manualJobs[0].ok, true);
    const newManualFiles = listFiles(downloadsDir).filter((f) => !beforeManualFiles.has(f));
    assert.ok(newManualFiles.length >= 1, 'Expected manual subtitle file on disk');
    verifyMagicBytes(newManualFiles[0], 'vtt');
    console.log(`[e2e] Verified YouTube mode controls + Manual URL VTT download: ${path.basename(newManualFiles[0])}`);

    await ytPopup.close();
    await ytTab.close();

    // ------------------------------------------------------------------------
    // 4. 3 Consecutive Back-to-Back Downloads (Zero Waiting Between Clicks)
    // ------------------------------------------------------------------------
    for (const prevFile of listFiles(downloadsDir)) {
      fs.unlinkSync(prevFile);
    }
    const beforeBatchFiles = new Set(listFiles(downloadsDir));
    const batchPopup = await openPopupForTab(context, EXPECTED_EXTENSION_ID, mediaTabId, runtimeErrors);
    const beforeBatchIds = await snapshotJobIds(batchPopup);
    await batchPopup.waitForFunction(
      () => document.querySelectorAll('[data-testid="media-item"]').length >= 3,
      null,
      { timeout: 10000 },
    );

    const rowMp4 = batchPopup.locator('[data-testid="media-item"]').filter({ hasText: /sample\.mp4/i }).first();
    const rowWav = batchPopup.locator('[data-testid="media-item"]').filter({ hasText: /tone\.wav/i }).first();
    const rowHls = batchPopup.locator('[data-testid="media-item"]').filter({ hasText: /stream\.m3u8/i }).first();

    // Pre-select formats before rapid consecutive clicks
    assert.ok(await selectFormatIfPresent(rowMp4, /^(?:Original\|original|Original|Orijinal)$/i), 'batch MP4 Original');
    assert.ok(await selectFormatIfPresent(rowWav, /MP3.*192|192kbps/i), 'batch WAV MP3 192k');
    assert.ok(await selectFormatIfPresent(rowHls, /^(?:Original\|original|Original|Orijinal)$/i), 'batch HLS Original');

    const btnMp4 = rowMp4.locator('[data-testid="media-download-btn"], button:has-text("İndir"), button:has-text("Download")').first();
    const btnWav = rowWav.locator('[data-testid="media-download-btn"], button:has-text("İndir"), button:has-text("Download")').first();
    const btnHls = rowHls.locator('[data-testid="media-download-btn"], button:has-text("İndir"), button:has-text("Download")').first();

    // Trigger all 3 rapidly back-to-back without awaiting job completion
    await btnMp4.click();
    await btnWav.click();
    await btnHls.click();

    const batchJobs = await waitForNewJobsTerminal(batchPopup, beforeBatchIds, 3, 60000);
    assert.equal(batchJobs.length, 3, 'Expected all 3 consecutive jobs tracked');
    for (const j of batchJobs) {
      assert.equal(j.state, 'done', `Expected consecutive job done, got: ${JSON.stringify(j)}`);
      assert.equal(j.ok, true, `Expected consecutive job ok=true, got: ${JSON.stringify(j)}`);
      assert.equal(Math.round(Number(j.percent)), 100, `Expected 100% progress, got: ${JSON.stringify(j)}`);
    }

    const newBatchFiles = listFiles(downloadsDir).filter((f) => !beforeBatchFiles.has(f));
    assert.equal(newBatchFiles.length, 3, `Expected 3 distinct output files on disk, got ${newBatchFiles.length}: ${newBatchFiles}`);

    const batchMp4 = newBatchFiles.find((f) => f.toLowerCase().endsWith('.mp4'));
    const batchMp3 = newBatchFiles.find((f) => f.toLowerCase().endsWith('.mp3'));
    const batchHls = newBatchFiles.find((f) => /\.(ts|mp4)$/i.test(f) && f !== batchMp4);
    assert.ok(batchMp4, `Missing MP4 output in batch: ${newBatchFiles}`);
    assert.ok(batchMp3, `Missing MP3 output in batch: ${newBatchFiles}`);
    assert.ok(batchHls, `Missing HLS output in batch: ${newBatchFiles}`);

    verifyMagicBytes(batchMp4, 'mp4');
    verifyMagicBytes(batchMp3, 'mp3');
    verifyMagicBytes(batchHls, batchHls.toLowerCase().endsWith('.ts') ? 'ts' : 'mp4');
    console.log('[e2e] Verified 3 consecutive back-to-back downloads:', newBatchFiles.map((f) => path.basename(f)));

    // ------------------------------------------------------------------------
    // 5. Mid-Flight Cancel (job-cancel)
    // ------------------------------------------------------------------------
    const beforeCancelIds = await snapshotJobIds(batchPopup);
    const cancelInput = batchPopup.locator('[data-testid="manual-url-input"]');
    if (!(await cancelInput.isVisible().catch(() => false))) {
      const drawerToggle = batchPopup.locator('summary, button').filter({ hasText: /URL|Manuel|Manual/i }).first();
      if ((await drawerToggle.count()) > 0) await drawerToggle.click();
    }
    await cancelInput.fill(`${baseUrl}/media/slow-cancel.mp4`);
    const cancelSelectWrap = batchPopup.locator('[data-testid="manual-format-select"]').locator('xpath=..');
    assert.ok(
      await selectFormatIfPresent(cancelSelectWrap, /^(?:Original\|original|Original|Orijinal)$/i),
      'Expected Original format option for cancel test',
    );
    await batchPopup.locator('[data-testid="manual-download-btn"]').click();

    const cancelBtn = batchPopup.locator('[data-testid="job-cancel"]').first();
    await cancelBtn.waitFor({ state: 'visible', timeout: 10000 });
    await cancelBtn.click();

    const cancelJobs = await waitForNewJobsTerminal(batchPopup, beforeCancelIds, 1, 15000);
    assert.equal(cancelJobs[0].state, 'failed', `Expected cancelled job in failed terminal state, got: ${JSON.stringify(cancelJobs[0])}`);
    assert.equal(cancelJobs[0].ok, false);
    assert.match(
      `${cancelJobs[0].status || ''} ${cancelJobs[0].error || ''}`,
      /İptal|cancel/i,
      'Expected cancellation status/error message',
    );
    console.log('[e2e] Verified mid-flight cancellation via [data-testid="job-cancel"]');
    await batchPopup.close();

    // ------------------------------------------------------------------------
    // 6. DRM (HTMLMediaElement.setMediaKeys) Warning Guard
    // ------------------------------------------------------------------------
    const drmTab = await context.newPage();
    drmTab.on('pageerror', (err) => runtimeErrors.push(`drmTab pageerror: ${err.message}`));
    await drmTab.goto(`${baseUrl}/pages/drm-eme.html`, { waitUntil: 'networkidle' });
    await drmTab.waitForFunction(() => window.__drmInvoked === true, null, { timeout: 10000 });
    await drmTab.waitForTimeout(400);

    const drmTabId = await getTabIdByUrlPrefix(sw, `${baseUrl}/pages/drm-eme.html`);
    const drmPopup = await openPopupForTab(context, EXPECTED_EXTENSION_ID, drmTabId, runtimeErrors);

    await drmPopup.locator('[data-testid="drm-banner"]').waitFor({ state: 'visible', timeout: 10000 });

    const drmItems = drmPopup.locator('[data-testid="tab-media-list"] [data-testid="media-item"]');
    const drmItemCount = await drmItems.count();
    assert.ok(drmItemCount > 0, 'Expected detected media items on DRM page to verify disabled download buttons');
    const dlButtons = drmPopup.locator('[data-testid="tab-media-list"] [data-testid="media-download-btn"]');
    const btnCount = await dlButtons.count();
    assert.equal(btnCount, drmItemCount, 'Expected one media-download-btn per DRM media item');
    for (let i = 0; i < btnCount; i += 1) {
      const btn = dlButtons.nth(i);
      assert.equal(await btn.isDisabled(), true, 'Expected download button disabled when DRM is detected');
      assert.equal((await btn.textContent())?.trim(), 'DRM Engelli', 'Expected DRM Engelli label on blocked button');
    }
    console.log(`[e2e] Verified DRM banner & ${btnCount} disabled DRM Engelli download button(s)`);
    await drmPopup.close();

    assert.equal(
      runtimeErrors.length,
      0,
      `Expected zero extension/page runtime errors, got:\n${runtimeErrors.join('\n')}`,
    );
    console.log('[e2e] ALL MV3 + NativeHost E2E ACCEPTANCE CHECKS PASSED.');
  } finally {
    if (context) {
      await context.close().catch(() => {});
    }
    if (serverHandle) {
      await new Promise((resolve) => serverHandle.server.close(() => resolve()));
    }
    for (const [key, backup] of regBackups.entries()) {
      restoreRegKey(key, backup);
    }
    // Brief retry for Windows file handle release on NativeHost.exe
    for (let attempt = 0; attempt < 5; attempt += 1) {
      try {
        fs.rmSync(tempRoot, { recursive: true, force: true });
        break;
      } catch {
        await new Promise((r) => setTimeout(r, 250));
      }
    }
  }
}

run().catch((err) => {
  console.error('[e2e] FAILED:', err);
  process.exitCode = 1;
});
