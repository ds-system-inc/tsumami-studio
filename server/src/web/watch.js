// Tsumami の視聴ページ. WHEP で再生し、つながらなければ LL-HLS に切り替える(方式は手でも選べる. 試験用).
// WHEP: 画質の選択(自動・固定)はセッションの `layer` に送り、遅延の目安は RTCPeerConnection の統計とサーバーの答えから出す.
// LL-HLS: Safari はそのまま再生し、ほかは hls.js(サーバーが配る `/web/hls.min.js`. 使うときだけ読み込む)の lowLatencyMode で再生する.
'use strict';

(() => {
  const cfg = JSON.parse(document.getElementById('tsumami-config').textContent);
  const params = new URLSearchParams(location.search);
  const token = params.get('token') || '';
  const $ = (id) => document.getElementById(id);
  const video = $('video');
  const overlay = $('overlay');
  const quality = $('quality');
  const modeSel = $('mode');

  /** つながるまで待つ時間(ms) */
  const CONNECT_TIMEOUT = 10000;
  /** つながらないとき、やり直すまで(ms) */
  const RETRY = 3000;

  let pc = null;
  let session = null; // WHEP のリソースの URL(Location)
  let statsTimer = 0;
  let mode = params.get('mode') === 'hls' ? 'hls' : 'whep';
  let failures = 0;
  let last = null; // 前回の統計(差分を取る)
  let server = null; // `layer` の答え
  let hls = null; // hls.js
  let hlsTimer = 0;
  let generation = 0; // 方式を切り替えたら古い処理を捨てる

  function show(msg) {
    overlay.textContent = msg || '';
    overlay.hidden = !msg;
  }

  function withToken(url) {
    if (!token) return url;
    return url + (url.includes('?') ? '&' : '?') + 'token=' + encodeURIComponent(token);
  }

  // ---- WHEP ----

  async function startWhep() {
    if (!cfg.whep) return fallback('この配信は WebRTC で見られません');
    stopWhep();
    stopHls();
    mode = 'whep';
    modeSel.value = 'whep';
    const gen = ++generation;
    show('つないでいます…');
    // TURN(視聴トークンが正しいときだけサーバーが入れる): UDP が通らない網でも relay でつなぐ
    pc = new RTCPeerConnection({ bundlePolicy: 'max-bundle', iceServers: cfg.iceServers || [] });
    pc.addTransceiver('video', { direction: 'recvonly' });
    pc.addTransceiver('audio', { direction: 'recvonly' });
    pc.ontrack = (ev) => {
      // 低遅延: ジッターバッファを小さく保つよう頼む(対応しているブラウザだけ)
      try { if ('jitterBufferTarget' in ev.receiver) ev.receiver.jitterBufferTarget = 0; } catch (_) {}
      try { if ('playoutDelayHint' in ev.receiver) ev.receiver.playoutDelayHint = 0; } catch (_) {}
      if (!video.srcObject) video.srcObject = new MediaStream();
      video.srcObject.addTrack(ev.track);
      video.play().catch(() => {});
    };
    const thisPc = pc;
    const connected = new Promise((resolve, reject) => {
      const t = setTimeout(() => reject(new Error('つながりませんでした')), CONNECT_TIMEOUT);
      thisPc.onconnectionstatechange = () => {
        const s = thisPc.connectionState;
        if (s === 'connected') { clearTimeout(t); resolve(); }
        if (s === 'failed') { clearTimeout(t); reject(new Error('接続に失敗しました')); }
        if ((s === 'disconnected' || s === 'closed') && thisPc === pc && session) onLost('接続が切れました');
      };
    });
    try {
      const offer = await thisPc.createOffer();
      await thisPc.setLocalDescription(offer);
      // サーバーは ICE-lite なので、こちらの候補は要らない(待たずに送る)
      const initial = quality.value || 'auto';
      const url = cfg.whep + (initial !== 'auto' ? '?rendition=' + encodeURIComponent(initial) : '');
      const headers = { 'Content-Type': 'application/sdp' };
      if (token) headers.Authorization = 'Bearer ' + token;
      const res = await fetch(url, { method: 'POST', headers, body: offer.sdp });
      if (res.status === 404) throw new Error('配信していません');
      if (!res.ok) throw new Error('WHEP ' + res.status + ': ' + (await res.text()));
      const loc = new URL(res.headers.get('Location'), location.href).href;
      // 待っている間に方式を切り替えた・やり直しが始まった: この接続のセッションだけを閉じて抜ける
      if (gen !== generation) {
        fetch(loc, { method: 'DELETE', keepalive: true }).catch(() => {});
        return;
      }
      session = loc;
      await thisPc.setRemoteDescription({ type: 'answer', sdp: await res.text() });
      await connected;
      if (gen !== generation) return;
      failures = 0;
      show('');
      statsTimer = setInterval(updateStats, 1000);
    } catch (e) {
      if (gen !== generation) return;
      stopWhep();
      failures += 1;
      // つながらないことが続き、LL-HLS があれば切り替える
      if (cfg.hls && failures >= 2 && !String(e.message).includes('配信していません')) return fallback(e.message);
      show(e.message + '. ' + RETRY / 1000 + ' 秒後にやり直します');
      setTimeout(() => { if (gen === generation) startWhep(); }, RETRY);
    }
  }

  function stopWhep() {
    clearInterval(statsTimer);
    statsTimer = 0;
    if (session) {
      // 終わったことをサーバーに知らせる(ページを閉じるときも届くように keepalive)
      fetch(session, { method: 'DELETE', keepalive: true }).catch(() => {});
      session = null;
    }
    if (pc) {
      pc.onconnectionstatechange = null;
      pc.close();
      pc = null;
    }
    video.srcObject = null;
    last = null;
    server = null;
  }

  function onLost(msg) {
    stopWhep();
    show(msg + '. つなぎ直します…');
    const gen = generation;
    setTimeout(() => { if (gen === generation) startWhep(); }, 1000);
  }

  async function setLayer(rendition) {
    if (!session) return;
    try {
      const res = await fetch(session + '/layer', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ rendition }),
      });
      if (res.ok) server = await res.json();
    } catch (_) {}
  }

  // ---- LL-HLS(予備) ----

  function fallback(reason) {
    stopWhep();
    if (!cfg.hls) {
      show(reason + '. ' + RETRY / 1000 + ' 秒後にやり直します');
      const gen = generation;
      setTimeout(() => { if (gen === generation) startWhep(); }, RETRY);
      return;
    }
    startHls(reason);
  }

  // Safari はそのまま再生する. ただし Safari(AVFoundation)が低遅延で再生するのは HTTP/2 のときだけなので、
  // HTTP のページでは MSE があれば hls.js を使う(MSE のない iPhone などはそのまま). ほかのブラウザは hls.js
  function useNative() {
    const ua = navigator.userAgent;
    const safari = /^((?!chrome|chromium|crios|android|edg).)*safari/i.test(ua);
    const mse = 'MediaSource' in window || 'ManagedMediaSource' in window;
    if (video.canPlayType('application/vnd.apple.mpegurl') === '') return false;
    if (!mse || params.get('player') === 'native') return true;
    if (params.get('player') === 'hlsjs') return false;
    return safari && location.protocol === 'https:';
  }

  let hlsLoading = null;
  function loadHlsJs() {
    if (window.Hls) return Promise.resolve();
    if (!hlsLoading) {
      hlsLoading = new Promise((resolve, reject) => {
        const el = document.createElement('script');
        el.src = '/web/hls.min.js';
        el.onload = resolve;
        el.onerror = () => { hlsLoading = null; reject(new Error('hls.js を読み込めません')); };
        document.head.appendChild(el);
      });
    }
    return hlsLoading;
  }

  async function startHls(reason) {
    stopWhep();
    stopHls();
    mode = 'hls';
    modeSel.value = 'hls';
    const gen = ++generation;
    if (!cfg.hls) { show('この配信は LL-HLS で見られません'); return; }
    show('LL-HLS につないでいます…' + (reason ? '(' + reason + ')' : ''));
    const src = new URL(withToken(cfg.hls), location.href).href;
    const retry = (msg) => {
      if (gen !== generation) return;
      stopHls();
      show(msg + '. ' + RETRY / 1000 + ' 秒後にやり直します');
      setTimeout(() => { if (gen === generation) startHls(); }, RETRY);
    };
    if (useNative()) {
      video.src = src;
      video.onerror = () => retry('LL-HLS を再生できません');
      video.onplaying = () => { if (gen === generation) show(''); };
      video.play().catch(() => {});
      setHlsQuality([]);
    } else {
      try { await loadHlsJs(); } catch (e) { return retry(e.message); }
      if (gen !== generation) return;
      if (!window.Hls || !window.Hls.isSupported()) { show('このブラウザは LL-HLS を再生できません'); return; }
      hls = new window.Hls({ lowLatencyMode: true, backBufferLength: 10 });
      hls.on(window.Hls.Events.MANIFEST_PARSED, () => {
        setHlsQuality(hls.levels);
        video.play().catch(() => {});
      });
      hls.on(window.Hls.Events.ERROR, (_, d) => { if (d.fatal) retry('LL-HLS: ' + (d.details || d.type)); });
      video.onplaying = () => { if (gen === generation) show(''); };
      hls.loadSource(src);
      hls.attachMedia(video);
    }
    hlsTimer = setInterval(updateHlsStats, 1000);
  }

  function stopHls() {
    clearInterval(hlsTimer);
    hlsTimer = 0;
    if (hls) { hls.destroy(); hls = null; }
    video.onerror = null;
    video.onplaying = null;
    if (video.src) { video.removeAttribute('src'); video.load(); }
  }

  // hls.js の画質(Safari は選べない)
  function setHlsQuality(levels) {
    quality.innerHTML = '';
    const auto = document.createElement('option');
    auto.value = 'auto';
    auto.textContent = '自動';
    quality.appendChild(auto);
    levels.forEach((l, i) => {
      const o = document.createElement('option');
      o.value = String(i);
      o.textContent = l.height ? l.height + 'p' : '画質 ' + i;
      quality.appendChild(o);
    });
    quality.value = 'auto';
    quality.disabled = !hls;
  }

  function updateHlsStats() {
    const parts = [];
    let playing = null; // 再生している位置の時刻(EXT-X-PROGRAM-DATE-TIME から)
    if (hls) {
      const l = hls.levels[hls.currentLevel];
      if (l) parts.push('画質 ' + (l.height || '-') + 'p', (l.width || 0) + 'x' + (l.height || 0), Math.round(l.bitrate / 1000) + 'kbps');
      parts.push('hls.js');
      if (hls.playingDate) playing = hls.playingDate.getTime();
      if (hls.latency) parts.push('ライブの端から ' + hls.latency.toFixed(2) + ' 秒');
    } else {
      parts.push('ネイティブ', (video.videoWidth || 0) + 'x' + (video.videoHeight || 0));
      if (typeof video.getStartDate === 'function') {
        const d = video.getStartDate().getTime();
        if (!Number.isNaN(d)) playing = d + video.currentTime * 1000;
      }
    }
    const buf = video.buffered.length ? video.buffered.end(video.buffered.length - 1) - video.currentTime : 0;
    parts.push('バッファ ' + buf.toFixed(2) + ' 秒');
    $('stats').textContent = parts.join(' ・ ');
    // サーバーに届いてから表示するまで(端末とサーバーの時計がそろっている前提). 配信する側の分は入らない
    $('latency').textContent = playing ? '遅延の目安 ≈ ' + ((Date.now() - playing) / 1000).toFixed(2) + ' 秒(サーバーに届いてから. 配信する側の分は入らない)' : '';
  }

  // ---- 統計と遅延の目安 ----

  async function updateStats() {
    if (!pc) return;
    if (session) {
      fetch(session + '/layer').then((r) => (r.ok ? r.json() : null)).then((s) => { if (s) { server = s; updateQuality(); } }).catch(() => {});
    }
    const report = await pc.getStats();
    let v = null;
    let rtt = null;
    report.forEach((s) => {
      if (s.type === 'inbound-rtp' && (s.kind === 'video' || s.mediaType === 'video')) v = s;
      if (s.type === 'candidate-pair' && s.nominated && s.currentRoundTripTime !== undefined) rtt = s.currentRoundTripTime;
    });
    if (!v) return;
    const now = { t: performance.now(), bytes: v.bytesReceived || 0, jb: v.jitterBufferDelay || 0, jbn: v.jitterBufferEmittedCount || 0,
      dec: v.totalDecodeTime || 0, decn: v.framesDecoded || 0 };
    let kbps = 0, jbMs = null, decMs = null;
    if (last) {
      const dt = (now.t - last.t) / 1000;
      kbps = dt > 0 ? ((now.bytes - last.bytes) * 8) / 1000 / dt : 0;
      if (now.jbn > last.jbn) jbMs = ((now.jb - last.jb) / (now.jbn - last.jbn)) * 1000;
      if (now.decn > last.decn) decMs = ((now.dec - last.dec) / (now.decn - last.decn)) * 1000;
    }
    last = now;
    const cur = server && server.current ? server.current : '-';
    const parts = [
      '画質 ' + cur + (server && server.pending ? ' → ' + server.pending : ''),
      (v.frameWidth || 0) + 'x' + (v.frameHeight || 0),
      (v.framesPerSecond || 0).toFixed(0) + 'fps',
      kbps.toFixed(0) + 'kbps',
    ];
    if (server && server.estimate_kbps) parts.push('帯域推定 ' + server.estimate_kbps + 'kbps');
    if (v.packetsLost) parts.push('欠け ' + v.packetsLost);
    $('stats').textContent = parts.join(' ・ ');

    // 遅延の目安 = サーバーの中 + 回線(往復の半分)+ ジッターバッファ + 復号. 配信する側の取り込み・符号化・送信は入らない
    const srv = server ? server.delay_ms : null;
    const net = rtt !== null ? (rtt * 1000) / 2 : server && server.rtt_ms ? server.rtt_ms / 2 : null;
    const items = [];
    let sum = 0;
    for (const [label, ms] of [['サーバーの中', srv], ['回線', net], ['ジッターバッファ', jbMs], ['復号', decMs]]) {
      if (ms === null || ms === undefined || Number.isNaN(ms)) continue;
      items.push(label + ' ' + ms.toFixed(0) + 'ms');
      sum += ms;
    }
    $('latency').textContent = items.length ? '遅延の目安 ≈ ' + sum.toFixed(0) + 'ms(' + items.join(' + ') + '. 配信する側の分は入らない)' : '';
  }

  function updateQuality() {
    if (!server || !server.renditions) return;
    const want = ['auto'].concat(server.renditions.map((r) => r.id));
    const have = Array.from(quality.options).map((o) => o.value);
    if (want.join() !== have.join()) {
      const sel = server.mode || 'auto';
      quality.innerHTML = '';
      for (const id of want) {
        const r = server.renditions.find((x) => x.id === id);
        const o = document.createElement('option');
        o.value = id;
        o.textContent = id === 'auto' ? '自動' : id === 'source' ? '元の画質' + (r && r.height ? '(' + r.height + 'p)' : '') : id;
        quality.appendChild(o);
      }
      quality.value = sel;
    }
  }

  quality.addEventListener('change', () => {
    if (mode === 'hls') {
      if (hls) hls.currentLevel = quality.value === 'auto' ? -1 : Number(quality.value);
    } else setLayer(quality.value);
  });
  modeSel.addEventListener('change', () => {
    failures = 0;
    if (modeSel.value === 'hls') startHls('手で選びました');
    else {
      quality.disabled = false;
      quality.innerHTML = '<option value="auto">自動</option>';
      startWhep();
    }
  });
  $('unmute').addEventListener('click', () => {
    video.muted = !video.muted;
    $('unmute').textContent = video.muted ? '音を出す' : '音を消す';
    video.play().catch(() => {});
  });
  window.addEventListener('pagehide', () => { stopWhep(); stopHls(); });

  // この端末の時計(テスト映像の時計と比べて、遅延を目で測る)
  const clock = $('clock');
  (function tick() {
    const ms = Date.now() % 60000;
    clock.textContent = String(Math.floor(ms / 1000)).padStart(2, '0') + '.' + String(ms % 1000).padStart(3, '0');
    requestAnimationFrame(tick);
  })();

  if (!cfg.hls) modeSel.querySelector('option[value=hls]').disabled = true;
  if (mode === 'hls') startHls('LL-HLS を指定しました');
  else startWhep();
})();
