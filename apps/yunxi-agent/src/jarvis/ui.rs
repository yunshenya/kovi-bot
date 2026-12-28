// SPDX-License-Identifier: GPL-3.0-only
//! 嵌入式单文件「芸汐多人群聊实战台 + 脑内实时透明窗」（零外部 CDN 依赖，HTTP + SSE）。

pub const JARVIS_INDEX_HTML: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>芸汐 · 多人群聊与脑内透明窗</title>
<style>
  :root {
    --bg: #0b101b; --panel: #131b2c; --panel2: #0e1625; --border: #24314a;
    --text: #e6eefb; --muted: #8ea1be; --accent: #56b6f7;
    --ok: #38d39f; --warn: #f5b942; --err: #f26d6d; --pink: #f48fb1;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    background: var(--bg); color: var(--text); height: 100vh; display: flex; flex-direction: column;
  }
  header {
    display: flex; align-items: center; justify-content: space-between; gap: 10px; flex-wrap: wrap;
    padding: 10px 16px; border-bottom: 1px solid var(--border); background: var(--panel);
  }
  header h1 { margin: 0; font-size: 15px; font-weight: 600; }
  .pill {
    display: inline-flex; align-items: center; gap: 6px; padding: 3px 10px;
    border-radius: 999px; font-size: 12px; border: 1px solid var(--border); color: var(--muted);
  }
  .dot { width: 8px; height: 8px; border-radius: 50%; background: var(--warn); }
  .dot.ok { background: var(--ok); }
  .dot.err { background: var(--err); }
  main { flex: 1; display: grid; grid-template-columns: 220px 1.55fr 1.05fr; min-height: 0; }
  @media (max-width: 1024px) { main { grid-template-columns: 1fr; } }
  .rooms-col {
    border-right: 1px solid var(--border); background: var(--panel2);
    display: flex; flex-direction: column; padding: 10px; gap: 8px; overflow-y: auto;
  }
  .room-btn {
    text-align: left; width: 100%; padding: 9px 10px; border-radius: 8px;
    border: 1px solid var(--border); background: var(--panel); color: var(--text);
    cursor: pointer; font-size: 13px; display: flex; flex-direction: column; gap: 3px;
  }
  .room-btn.active { border-color: var(--accent); background: #192b46; }
  .room-sub { font-size: 11px; color: var(--muted); }
  .chat-col { display: flex; flex-direction: column; border-right: 1px solid var(--border); min-height: 0; }
  .room-bar {
    padding: 10px 14px; border-bottom: 1px solid var(--border); background: var(--panel2);
    display: flex; align-items: center; justify-content: space-between; gap: 8px; flex-wrap: wrap;
  }
  .atmo-line { font-size: 12px; color: var(--accent); }
  #feed { flex: 1; overflow-y: auto; padding: 14px; display: flex; flex-direction: column; gap: 8px; }
  .msg {
    max-width: 82%; padding: 9px 13px; border-radius: 12px; line-height: 1.48; font-size: 14px;
    border: 1px solid var(--border); background: var(--panel); white-space: pre-wrap;
  }
  .msg.owner { align-self: flex-end; background: #193152; border-color: #2b4e7c; }
  .msg.yunxi { align-self: flex-start; background: #231932; border-color: #4f3574; }
  .msg.react { align-self: flex-start; background: #182722; border-color: #295948; font-size: 13px; }
  .msg.peer { align-self: flex-start; background: #131b2c; border-color: #263653; }
  .msg.alert { align-self: stretch; max-width: 100%; border-color: var(--warn); background: #261e12; }
  .msg .meta { font-size: 11px; color: var(--muted); margin-bottom: 3px; display:flex; align-items:center; gap:6px; justify-content:space-between; }
  .msg img.att-img { max-width: 260px; max-height: 220px; border-radius: 8px; margin-top: 6px; border: 1px solid var(--border); cursor: pointer; display: block; }
  .att-badge { display: inline-block; font-size: 11px; color: var(--accent); margin-top: 4px; }
  .img-preview-bar { display: none; align-items: center; gap: 8px; padding: 6px 14px; background: var(--panel2); border-top: 1px solid var(--border); font-size: 12px; color: var(--muted); }
  .img-preview-bar.show { display: flex; }
  .img-preview-bar img { height: 46px; border-radius: 6px; border: 1px solid var(--border); }
  .cam-video { width: 100%; border-radius: 8px; border: 1px solid var(--border); background: #060911; max-height: 155px; object-fit: cover; display: none; margin-top: 6px; }
  .cam-video.on { display: block; }
  button.recording { background: #6b1d2a; border-color: #f26d6d; color: #fff; }
  button.mini-tts { padding: 1px 6px; font-size: 11px; border-radius: 5px; background: transparent; border-color: var(--border); color: var(--muted); }
  button.mini-tts:hover { color: var(--text); border-color: var(--accent); }
  .composer {
    display: flex; gap: 6px; padding: 10px 14px; border-top: 1px solid var(--border);
    background: var(--panel); flex-wrap: wrap;
  }
  input, select, button {
    font: inherit; color: var(--text); background: var(--panel2); border: 1px solid var(--border);
    border-radius: 8px; padding: 7px 10px; font-size: 13px;
  }
  input:focus, select:focus { outline: 1px solid var(--accent); }
  button { cursor: pointer; background: #1c3556; border-color: #2d5587; font-weight: 500; }
  button:hover { background: #254673; }
  button.accent { background: #274a3c; border-color: #388e6c; }
  button.secondary { background: #162033; border-color: var(--border); }
  button.danger { background: #461b22; border-color: #7c2d39; }
  .side-col { overflow-y: auto; padding: 12px; display: flex; flex-direction: column; gap: 10px; }
  .card { background: var(--panel); border: 1px solid var(--border); border-radius: 10px; padding: 11px; }
  .card h2 { margin: 0 0 8px 0; font-size: 12px; color: var(--accent); letter-spacing: 0.5px; text-transform: uppercase; }
  .kv { display: grid; grid-template-columns: 1fr auto; gap: 5px 8px; font-size: 12px; }
  .kv .k { color: var(--muted); }
  .brain-list { display: flex; flex-direction: column; gap: 7px; max-height: 310px; overflow-y: auto; }
  .brain-item {
    padding: 8px; border-radius: 8px; background: var(--panel2); border: 1px solid var(--border); font-size: 12px;
  }
  .brain-item .top { display: flex; justify-content: space-between; gap: 6px; margin-bottom: 3px; }
  .tag-silent { color: var(--ok); font-weight: 600; }
  .tag-speak { color: var(--pink); font-weight: 600; }
  .tag-warn { color: var(--warn); font-weight: 600; }
  .row { display: flex; gap: 6px; margin-top: 7px; }
  .row input { flex: 1; min-width: 0; font-size: 12px; padding: 5px 8px; }
  .row button { font-size: 12px; padding: 5px 9px; }
  ul.list { list-style: none; margin: 6px 0 0 0; padding: 0; display: flex; flex-direction: column; gap: 5px; font-size: 12px; }
  ul.list li { display: flex; justify-content: space-between; align-items: center; gap: 6px; padding: 5px 8px; border-radius: 6px; background: var(--panel2); border: 1px solid var(--border); }
</style>
</head>
<body>
<header>
  <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap;">
    <h1>芸汐 · 多人群聊 &amp; 社交 INTACT-JEPA 实时控制台</h1>
    <span class="pill"><span id="sseDot" class="dot"></span><span id="sseText">连接中</span></span>
    <span class="pill" id="llmPill">LLM: --</span>
  </div>
  <div style="display:flex;gap:6px;align-items:center;flex-wrap:wrap;">
    <button id="ttsToggleBtn" class="secondary" onclick="toggleAutoTts()">🔇 语音播报:关</button>
    <input id="tokenInput" type="password" placeholder="Jarvis Token" style="width:155px;padding:5px 8px;font-size:12px;" />
    <button class="secondary" onclick="saveToken()">连接</button>
    <button class="danger" onclick="sendCorrection()">纠正本群习惯</button>
  </div>
</header>
<main>
  <aside class="rooms-col">
    <div style="font-size:12px;color:var(--muted);font-weight:600;">多人群聊 / 平台频道</div>
    <div id="roomList" style="display:flex;flex-direction:column;gap:6px;"></div>
    <div class="row" style="margin-top:auto;">
      <input id="newRoomTitle" placeholder="新群聊名" />
      <button class="secondary" onclick="createRoom()">建群</button>
    </div>
  </aside>
  <section class="chat-col">
    <div class="room-bar">
      <div>
        <strong id="roomTitle">30人大群大厅（实战读空气）</strong>
        <div class="atmo-line" id="atmoLine">空气检测就绪</div>
        <div class="atmo-line" id="turnStatus" role="status" aria-live="polite"></div>
      </div>
      <div style="display:flex;gap:6px;">
        <button class="accent" onclick="simulateCrowd()">模拟 30 人高频乱聊</button>
        <button class="secondary" onclick="refreshAll()">刷新</button>
      </div>
    </div>
    <div id="feed"></div>
    <div id="imgPreviewBar" class="img-preview-bar">
      <img id="imgPreviewThumb" alt="预览" />
      <span id="imgPreviewInfo">已选图片</span>
      <button type="button" class="secondary" style="margin-left:auto;padding:3px 8px;font-size:11px;" onclick="clearPendingImage()">移除</button>
    </div>
    <form class="composer" onsubmit="sendRoomMsg(event)">
      <input id="senderName" value="小王" style="width:70px;" title="发言人昵称（可切不同群友）" />
      <select id="senderRole" title="与芸汐的熟络身份">
        <option value="familiar">熟人</option>
        <option value="owner">主人</option>
        <option value="stranger">陌生路人</option>
      </select>
      <input id="imgFileInput" type="file" accept="image/*" style="display:none;" onchange="onImagePicked(event)" />
      <button type="button" class="secondary" title="上传图片（也支持直接粘贴/拖拽图片）" onclick="document.getElementById('imgFileInput').click()">📷</button>
      <button type="button" id="micBtn" class="secondary" title="点击开始/停止语音输入" onclick="toggleVoiceInput()">🎙️</button>
      <input id="chatInput" style="flex:1;min-width:140px;" placeholder="发消息、直接 Ctrl+V 粘图，或点 🎙️ 说话..." autocomplete="off" />
      <button type="submit">发送</button>
    </form>
  </section>
  <aside class="side-col">
    <div class="card">
      <h2>芸汐脑内实时透明窗（为何闭嘴 / 接话 / 咽回）</h2>
      <div class="brain-list" id="brainList"></div>
    </div>
    <div class="card">
      <h2>👁️ 多模态感官（看图 / 语音 / 实时摄像头）</h2>
      <div class="kv" id="mmBox"></div>
      <video id="camVideo" class="cam-video" autoplay playsinline muted></video>
      <canvas id="camCanvas" style="display:none;"></canvas>
      <div id="camTelemetry" style="margin-top:6px;font-size:11px;color:var(--muted);">摄像头待机：开启后每 3 秒送入纯 Rust 视觉编码器，静止 0 Token，突变才唤醒大脑。</div>
      <div class="row" style="align-items:center;">
        <button id="camBtn" class="accent" onclick="toggleCamera()">📹 开启摄像头感知</button>
        <label style="font-size:11px;color:var(--muted);display:flex;align-items:center;gap:4px;">
          <input id="camAutoReact" type="checkbox" checked /> 突变主动回应
        </label>
      </div>
    </div>
    <div class="card">
      <h2>13 大纯 Rust 神经网络仪表盘（零提示词工程）</h2>
      <div class="kv" id="jepaBox"></div>
      <div id="hopfieldBox" style="margin-top:8px;font-size:11px;color:var(--muted);"></div>
      <div class="row">
        <button onclick="triggerSleep()">执行睡眠巩固</button>
        <button class="secondary" onclick="trainJepa()">训练社交 JEPA 对照候选</button>
        <button class="secondary" onclick="refreshAll()">同步</button>
      </div>
    </div>
    <div class="card">
      <h2>云端手脚执行 &amp; Layer 0 高风险审批</h2>
      <div class="brain-list" id="toolList" style="max-height:170px;"></div>
      <ul class="list" id="approvalList" style="margin-top:8px;"></ul>
    </div>
    <div class="card">
      <h2>投递结果待核对</h2>
      <ul class="list" id="unknownDeliveries"></ul>
    </div>
    <div class="card">
      <h2>宿主机巡检 &amp; 定时提醒</h2>
      <div class="kv" id="hostBox"></div>
      <ul class="list" id="remList"></ul>
      <div class="row">
        <input id="remTitle" placeholder="添加后台提醒（无人说话也会准点提醒）" />
        <input id="remSecs" type="number" min="5" value="60" style="max-width:68px;" />
        <button class="secondary" onclick="addReminder()">定闹钟</button>
      </div>
    </div>
  </aside>
</main>
<script>
let token = localStorage.getItem('jarvis_token') || '';
if (location.hash.startsWith('#token=')) {
  token = decodeURIComponent(location.hash.slice(7));
  localStorage.setItem('jarvis_token', token);
  history.replaceState(null, '', location.pathname);
}
document.getElementById('tokenInput').value = token;
let currentRoom = 'room:crowd-lobby';
let roomsCache = Object.create(null);
let es = null;
let pendingImageDataUrl = null;
let autoTtsEnabled = localStorage.getItem('jarvis_auto_tts') === '1';
const spokenIds = new Set();
let playbackEpoch = 0, playback = Promise.resolve(), stopAudio = null, ttsRequest = null;
let refreshTimer = null, roomVersion = 0, statusVersion = 0;
let refreshBusy = false, refreshAgain = false;
let speechRec = null;
let mediaRec = null;
let mediaChunks = [];
let isRecording = false;
let camStream = null;
let camTimer = null;

function updateTtsBtn() {
  const b = document.getElementById('ttsToggleBtn');
  if (b) b.textContent = autoTtsEnabled ? '🔊 语音播报:开' : '🔇 语音播报:关';
}
updateTtsBtn();
function toggleAutoTts() {
  autoTtsEnabled = !autoTtsEnabled;
  if (!autoTtsEnabled) stopPlayback();
  localStorage.setItem('jarvis_auto_tts', autoTtsEnabled ? '1' : '0');
  updateTtsBtn();
}
function stopPlayback() {
  playbackEpoch++;
  if (ttsRequest) ttsRequest.abort();
  if (stopAudio) stopAudio();
  playback = Promise.resolve();
}
function changeRoom(id) {
  if (currentRoom === id) return;
  stopPlayback();
  currentRoom = id;
  roomVersion++;
  statusVersion++;
  renderFeed();
}
function enqueueSpeech(p) {
  if (!autoTtsEnabled || p.room_id !== currentRoom || !p.event_id || !p.text) return;
  if (p.kind !== 'reply' && p.kind !== 'vision_notice') return;
  const key = JSON.stringify([p.room_id, p.event_id]);
  if (spokenIds.has(key)) return;
  spokenIds.add(key);
  if (spokenIds.size > 512) spokenIds.delete(spokenIds.values().next().value);
  speakText(p.text, p.suggested_tts_rate);
}
function messageId() {
  return globalThis.crypto?.randomUUID?.() || String(Date.now()) + '-' + Math.random().toString(36).slice(2);
}
function speakText(text, rateOverride) {
  const epoch = playbackEpoch;
  playback = playback.then(() => playSpeech(text, rateOverride, epoch)).catch(() => {});
  return playback;
}
async function playSpeech(text, rateOverride, epoch) {
  if (epoch !== playbackEpoch || !text || !text.trim() || !token) return;
  const controller = new AbortController();
  ttsRequest = controller;
  const timeout = setTimeout(() => controller.abort(), 30000);
  try {
    const res = await fetch('/api/jarvis/multimodal/tts', {
      signal: controller.signal,
      method: 'POST', headers: headers(),
      body: JSON.stringify({ text, speed: rateOverride || null })
    });
    if (!res.ok) return;
    const ct = res.headers.get('content-type') || '';
    if (ct.startsWith('audio/')) {
      const blob = await res.blob();
      if (epoch !== playbackEpoch) return;
      const url = URL.createObjectURL(blob);
      try {
        const audio = new Audio(url);
        await new Promise((done) => {
          stopAudio = () => { audio.pause(); done(); };
          audio.onended = audio.onerror = done;
          audio.play().catch(done);
        });
      } finally { URL.revokeObjectURL(url); }
      return;
    }
    const data = await res.json();
    if (data.mode === 'browser_speech_synthesis' && 'speechSynthesis' in window) {
      if (epoch !== playbackEpoch) return;
      const u = new SpeechSynthesisUtterance(data.text);
      u.lang = data.lang || 'zh-CN';
      u.rate = data.rate || 1.0;
      u.pitch = data.pitch || 1.05;
      await new Promise((done) => {
        stopAudio = () => { window.speechSynthesis.cancel(); done(); };
        u.onend = u.onerror = done;
        window.speechSynthesis.speak(u);
      });
    }
  } finally {
    clearTimeout(timeout);
    if (ttsRequest === controller) { ttsRequest = null; stopAudio = null; }
  }
}
function setPendingImage(dataUrl, label) {
  pendingImageDataUrl = dataUrl;
  document.getElementById('imgPreviewThumb').src = dataUrl;
  document.getElementById('imgPreviewInfo').textContent = label || '已附带图片（发送后由视觉引擎感知）';
  document.getElementById('imgPreviewBar').classList.add('show');
}
function clearPendingImage() {
  pendingImageDataUrl = null;
  document.getElementById('imgPreviewBar').classList.remove('show');
  document.getElementById('imgFileInput').value = '';
}
function loadImageFile(file) {
  if (!file || !file.type.startsWith('image/')) return;
  const reader = new FileReader();
  reader.onload = () => setPendingImage(reader.result, `${file.name || '剪贴板图片'} (${Math.round(file.size/1024)} KB)`);
  reader.readAsDataURL(file);
}
function onImagePicked(ev) {
  const f = ev.target.files && ev.target.files[0];
  if (f) loadImageFile(f);
}
document.addEventListener('paste', (ev) => {
  const items = ev.clipboardData?.items || [];
  for (const it of items) {
    if (it.type && it.type.startsWith('image/')) {
      loadImageFile(it.getAsFile());
      ev.preventDefault();
      break;
    }
  }
});
document.addEventListener('dragover', (ev) => ev.preventDefault());
document.addEventListener('drop', (ev) => {
  ev.preventDefault();
  const f = ev.dataTransfer?.files?.[0];
  if (f && f.type.startsWith('image/')) loadImageFile(f);
});
async function toggleVoiceInput() {
  const btn = document.getElementById('micBtn');
  if (isRecording) {
    isRecording = false;
    btn.classList.remove('recording');
    btn.textContent = '🎙️';
    if (speechRec) { try { speechRec.stop(); } catch (_) {} }
    if (mediaRec && mediaRec.state !== 'inactive') { try { mediaRec.stop(); } catch (_) {} }
    return;
  }
  const SR = window.SpeechRecognition || window.webkitSpeechRecognition;
  isRecording = true;
  btn.classList.add('recording');
  btn.textContent = '⏹️';
  let finalTranscript = '';
  let audioB64 = null;
  const recordingRoom = currentRoom, recordingId = messageId();
  const recordingToken = token;
  const sendVoicePayload = async () => {
    if (token !== recordingToken) return;
    const version = roomVersion;
    if (!finalTranscript.trim() && !audioB64) return;
    const sender_name = document.getElementById('senderName').value.trim() || '主人';
    const role = document.getElementById('senderRole').value;
    const res = await fetch('/api/jarvis/multimodal/audio', {
      method: 'POST', headers: headers(),
      body: JSON.stringify({
        room_id: recordingRoom, message_id: recordingId, sender_name, role,
        transcript: finalTranscript.trim() || null,
        audio_base64: audioB64, mime_type: 'audio/webm', rms_energy: 0.72
      })
    });
    if (res.ok) {
      const out = await res.json();
      if (recordingToken !== token) return;
      if (out.queued && version === roomVersion && recordingRoom === currentRoom) showTurnState('queued');
      enqueueSpeech({ room_id: recordingRoom, event_id: out.reply_id, kind: 'reply', text: out.reply, suggested_tts_rate: out.suggested_tts_rate });
    }
    refreshAll();
  };
  if (SR) {
    speechRec = new SR();
    speechRec.lang = 'zh-CN';
    speechRec.interimResults = false;
    speechRec.onresult = (e) => {
      finalTranscript = Array.from(e.results).map(r => r[0].transcript).join('');
      document.getElementById('chatInput').value = finalTranscript;
    };
    speechRec.onend = () => {
      isRecording = false;
      btn.classList.remove('recording');
      btn.textContent = '🎙️';
      if (finalTranscript.trim()) {
        document.getElementById('chatInput').value = '';
        sendVoicePayload();
      }
    };
    speechRec.onerror = () => {
      isRecording = false;
      btn.classList.remove('recording');
      btn.textContent = '🎙️';
    };
    speechRec.start();
  } else if (navigator.mediaDevices?.getUserMedia) {
    try {
      const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
      mediaChunks = [];
      mediaRec = new MediaRecorder(stream);
      mediaRec.ondataavailable = (e) => { if (e.data.size > 0) mediaChunks.push(e.data); };
      mediaRec.onstop = () => {
        stream.getTracks().forEach(t => t.stop());
        const blob = new Blob(mediaChunks, { type: 'audio/webm' });
        const reader = new FileReader();
        reader.onload = () => { audioB64 = reader.result; sendVoicePayload(); };
        reader.readAsDataURL(blob);
      };
      mediaRec.start();
    } catch (_) {
      isRecording = false;
      btn.classList.remove('recording');
      btn.textContent = '🎙️';
      alert('无法访问麦克风，请检查浏览器 HTTPS 权限。');
    }
  } else {
    isRecording = false;
    btn.classList.remove('recording');
    btn.textContent = '🎙️';
    alert('当前浏览器不支持语音识别或麦克风接口。');
  }
}
async function toggleCamera() {
  const btn = document.getElementById('camBtn');
  const video = document.getElementById('camVideo');
  const info = document.getElementById('camTelemetry');
  if (camStream) {
    clearInterval(camTimer); camTimer = null;
    camStream.getTracks().forEach(t => t.stop()); camStream = null;
    video.classList.remove('on'); video.srcObject = null;
    btn.textContent = '📹 开启摄像头感知';
    info.textContent = '摄像头已关闭。';
    return;
  }
  try {
    camStream = await navigator.mediaDevices.getUserMedia({ video: { width: 480, height: 360 }, audio: false });
    video.srcObject = camStream;
    video.classList.add('on');
    btn.textContent = '⏹️ 关闭摄像头';
    info.textContent = '实时视觉感知运行中（每 3 秒送入纯 Rust 视觉编码器）...';
    const sendFrame = async () => {
      if (!camStream || !token || video.videoWidth === 0) return;
      const canvas = document.getElementById('camCanvas');
      canvas.width = 420;
      canvas.height = Math.round(420 * (video.videoHeight / video.videoWidth));
      canvas.getContext('2d').drawImage(video, 0, 0, canvas.width, canvas.height);
      const b64 = canvas.toDataURL('image/jpeg', 0.72);
      const auto_react = document.getElementById('camAutoReact').checked;
      const res = await fetch('/api/jarvis/multimodal/camera-frame', {
        method: 'POST', headers: headers(),
        body: JSON.stringify({ room_id: currentRoom, image_base64: b64, auto_react })
      });
      if (res.ok) {
        const d = await res.json();
        const f = d.features || {};
        info.textContent = `帧变化 ${((f.motion_score||0)*100).toFixed(1)}% · ${f.dominant_tone||'--'} · 动作=${d.brain_action_class} · 惊讶=${(d.jepa_surprise||0).toFixed(2)}${d.triggered ? ' [已唤醒]' : ' [静观0Token]'}`;
        if (d.triggered) refreshAll();
      }
    };
    camTimer = setInterval(sendFrame, 3000);
    setTimeout(sendFrame, 700);
  } catch (e) {
    alert('无法打开摄像头：' + e.message);
  }
}

function headers() { return { 'Content-Type': 'application/json', 'Authorization': 'Bearer ' + token }; }
function saveToken() {
  stopPlayback();
  spokenIds.clear();
  roomsCache = Object.create(null);
  roomVersion++;
  statusVersion++;
  renderFeed();
  token = document.getElementById('tokenInput').value.trim();
  localStorage.setItem('jarvis_token', token);
  connectSse();
  refreshAll();
}
function showTurnState(state) {
  const label = state === 'queued' ? '已排队，稍后在这里显示结果'
    : state === 'running' ? '正在处理本房间的消息'
    : state === 'timeout' ? '本轮推理已超时，等待新消息。已提交的动作仍会核对。'
    : '';
  const node = document.getElementById('turnStatus');
  if (node.textContent !== label) node.textContent = label;
}
function renderFeed() {
  const feed = document.getElementById('feed');
  feed.innerHTML = '';
  const data = roomsCache[currentRoom];
  showTurnState(data?.turn_state);
  if (!data) return;
  document.getElementById('roomTitle').textContent = `${data.meta.title} (${data.meta.platform} · ${data.meta.member_count}人)`;
  document.getElementById('atmoLine').textContent = '空气：' + (data.atmosphere?.focus_thread_summary || '安静');
  for (const m of (data.messages || [])) {
    const div = document.createElement('div');
    const cls = m.role === 'owner' ? 'owner' : (m.role === 'yunxi' ? (m.text.startsWith('[轻点表情') ? 'react' : 'yunxi') : 'peer');
    div.className = 'msg ' + cls;
    const meta = document.createElement('div');
    meta.className = 'meta';
    const layer = m.layer ? ` · ${m.layer}` : '';
    const leftMeta = document.createElement('span');
    leftMeta.textContent = `${m.sender_name} (${m.role})${layer} · ${new Date(m.at_ms).toLocaleTimeString()}`;
    meta.appendChild(leftMeta);
    if (m.role === 'yunxi' && !m.text.startsWith('[轻点表情')) {
      const ttsBtn = document.createElement('button');
      ttsBtn.type = 'button';
      ttsBtn.className = 'mini-tts';
      ttsBtn.textContent = '🔊';
      ttsBtn.title = '朗读这句话';
      ttsBtn.onclick = () => speakText(m.text);
      meta.appendChild(ttsBtn);
    }
    const body = document.createElement('div');
    body.textContent = m.text;
    div.appendChild(meta);
    div.appendChild(body);
    for (const att of (m.attachments || [])) {
      if (att.media_url) {
        const img = document.createElement('img');
        img.className = 'att-img';
        const sep = att.media_url.includes('?') ? '&' : '?';
        const fullUrl = `${att.media_url}${sep}token=${encodeURIComponent(token)}`;
        img.src = fullUrl;
        img.alt = att.summary || '图片';
        img.onclick = () => window.open(fullUrl, '_blank');
        div.appendChild(img);
      } else if (att.summary) {
        const badge = document.createElement('div');
        badge.className = 'att-badge';
        badge.textContent = att.summary;
        div.appendChild(badge);
      }
    }
    feed.appendChild(div);
  }
  feed.scrollTop = feed.scrollHeight;
}
function renderBrain(items) {
  const box = document.getElementById('brainList');
  box.innerHTML = '';
  const list = [...(items || [])].reverse().slice(0, 18);
  if (list.length === 0) {
    box.innerHTML = '<div style="color:var(--muted);font-size:12px;">点击「模拟 30 人高频乱聊」或在群里发句话，这里会实时直播芸汐的读空气与 INTACT-JEPA 反事实决策。</div>';
    return;
  }
  for (const b of list) {
    const div = document.createElement('div');
    div.className = 'brain-item';
    const cls = b.decision.includes('闭嘴') ? 'tag-silent' : (b.decision.includes('咽回') || b.decision.includes('等') ? 'tag-warn' : 'tag-speak');
    const gain = typeof b.speak_net_gain === 'number' ? ` · 开口净收益 ${(b.speak_net_gain >= 0 ? '+' : '') + b.speak_net_gain.toFixed(2)}` : '';
    div.innerHTML = `<div class="top"><span class="${cls}">${b.decision}</span><span style="color:var(--muted)">${b.layer}${gain}</span></div>` +
      `<div style="color:var(--text);margin-bottom:2px;">${b.reason}</div>` +
      `<div style="color:var(--muted);font-size:11px;">${b.crowd_summary}</div>`;
    box.appendChild(div);
  }
}
function connectSse() {
  if (es) es.close();
  es = null;
  const dot = document.getElementById('sseDot');
  const txt = document.getElementById('sseText');
  if (!token) { dot.className = 'dot err'; txt.textContent = '请填 Token'; return; }
  const stream = new EventSource('/api/jarvis/events?token=' + encodeURIComponent(token));
  es = stream;
  stream.onopen = () => {
    if (stream !== es) return;
    dot.className = 'dot ok';
    txt.textContent = 'SSE 在线';
    // 断线期间可能已结算。沿用房间游标追赶，不能重发上一条输入。
    scheduleRoomRefresh();
  };
  stream.onerror = () => {
    if (stream !== es) return;
    dot.className = 'dot err';
    txt.textContent = '重连中';
  };
  stream.onmessage = (ev) => {
    if (stream !== es) return;
    try {
      const p = JSON.parse(ev.data);
      if (p.kind === "bridge_probe") return;
      enqueueSpeech(p);
      if (p.room_id === currentRoom || !roomsCache[p.room_id]) scheduleRoomRefresh();
    } catch (_) {}
  };
}
function scheduleRoomRefresh() {
  if (refreshTimer !== null) return;
  if (refreshBusy) { refreshAgain = true; return; }
  refreshTimer = setTimeout(async () => {
    refreshTimer = null;
    refreshBusy = true;
    try { await refreshRooms(); } catch (_) {}
    finally {
      refreshBusy = false;
      if (refreshAgain) { refreshAgain = false; scheduleRoomRefresh(); }
    }
  }, 100);
}
async function refreshRooms() {
  if (!token) return;
  const room = currentRoom, version = ++roomVersion;
  const previous = roomsCache[room]?.messages || [];
  const query = new URLSearchParams({room_id: room});
  if (previous.length) query.set('after', previous.at(-1).id);
  const res = await fetch('/api/jarvis/rooms?' + query, {headers: headers()});
  if (!res.ok) return;
  const r = await res.json();
  if (room !== currentRoom || version !== roomVersion) return;
  const next = Object.create(null);
  const rl = document.getElementById('roomList');
  rl.innerHTML = '';
  for (const item of r.rooms) {
    if (item.meta.id === room && !item.reset) {
      item.messages = previous.concat(item.messages || []).slice(-120);
    }
    next[item.meta.id] = item;
    const btn = document.createElement('button');
    btn.className = 'room-btn' + (item.meta.id === currentRoom ? ' active' : '');
    btn.onclick = () => { changeRoom(item.meta.id); refreshAll(); };
    const label = document.createElement('span');
    label.textContent = item.meta.title;
    const count = document.createElement('span');
    count.className = 'room-sub';
    count.textContent = item.meta.platform + ' · ' + item.meta.member_count + '人 · ' + item.count + '条';
    btn.append(label, count);
    rl.appendChild(btn);
  }
  roomsCache = next;
  if (!roomsCache[room] && r.rooms.length > 0) {
    changeRoom(r.rooms[0].meta.id);
    scheduleRoomRefresh();
    return;
  }
  renderFeed();
  renderBrain(r.brain_log);
}
async function refreshAll() {
  if (!token) return;
  const room = currentRoom, version = ++statusVersion;
  const [stRes] = await Promise.all([
    fetch('/api/jarvis/status?room_id=' + encodeURIComponent(room), { headers: headers() }),
    refreshRooms()
  ]);
  if (!stRes.ok) return;
  const s = await stRes.json();
  if (version !== statusVersion || room !== currentRoom) return;
  document.getElementById('llmPill').textContent = 'LLM: ' + s.llm.model_name + (s.llm.live ? ' (在线)' : ' (活人离线兜底)');
  const mm = s.multimodal || {};
  const cam = s.camera || {};
  document.getElementById('mmBox').innerHTML = `
    <span class="k">视觉看图</span><span>${mm.vision_vlm_enabled ? 'VLM 在线 · ' + mm.vision_model : '纯 Rust 视觉编码器（可配 JARVIS_VISION_*）'}</span>
    <span class="k">语音识别 (STT)</span><span>${mm.stt_mode || 'browser_web_speech_api'}</span>
    <span class="k">语音合成 (TTS)</span><span>${mm.tts_mode || 'browser_speech_synthesis'}</span>
    <span class="k">摄像头累计帧 / 唤醒</span><span>${cam.frames_received ?? 0} 帧 · 显著唤醒 ${cam.salient_triggers ?? 0} 次</span>`;
  const cost = s.model_http?.totals || {};
  const incidence = (n, total) => Number.isFinite(n) && total > 0
    ? `${(n * 100 / total).toFixed(1)}%（${n}/${total}）` : '暂无可核对样本';
  const ratio = x => typeof x === 'number' ? (x * 100).toFixed(1) + '%' : '未知';
  const ns = s.neural_suite || {};
  const aff = ns.critic_affect || { valence: 0, arousal: 0, energy: 0, curiosity_reserve: 0 };
  const routeTxt = s.last_open_route?.selected_tool
    ? `${s.last_open_route.selected_tool} (${(s.last_open_route.confidence*100).toFixed(0)}%)`
    : (s.last_route_prediction
        ? `${s.last_route_prediction.predicted} (${(s.last_route_prediction.confidence*100).toFixed(0)}%)`
        : '待触发');
  const attnTxt = s.last_set_attention?.focus_actor || '待感知';
  const prosTxt = s.last_prosody
    ? `tokens=${s.last_prosody.max_tokens} · temp=${s.last_prosody.temperature.toFixed(2)} · 意愿=${(s.last_prosody.speak_willingness*100).toFixed(0)}%`
    : '待发声';
  const predicted = s.last_turn_eou?.predicted_wait_ms;
  const pacing = s.last_turn_pacing;
  const planned = pacing?.scheduled_wait_ms;
  const waitTxt = typeof predicted !== 'number' ? '待预测'
    : `模型预测 ${predicted} ms` + (pacing
      ? (typeof planned === 'number' ? ` · 计划等待 ${planned} ms` : ' · 未排期')
      : '');
  const assessment = s.last_naturalness_assessment;
  const comparison = s.naturalness_comparison;
  const verdict = {natural:'偏自然', unnatural:'偏生硬', uncertain:'信号不一致',
    insufficient_contrast:'标定句区分不足', unsupported:'超出对照范围'};
  const comparisonTxt = comparison?.confirmed
    ? `v${comparison.version} · 在役覆盖 ${incidence(comparison.serving_decided, comparison.confirmed)}`
      + ` · 对照覆盖 ${incidence(comparison.comparison_decided, comparison.confirmed)}`
      + ` · 最近对照 ${verdict[comparison.last] ?? '未判定'}` : '暂无已确认发言';
  const natTxt = (assessment?.abstained
    ? `未判定（原分 ${ratio(assessment.raw)}，去除数字及字母加分后 ${ratio(assessment.without_density_bonus)}）`
    : (typeof s.last_naturalness === 'number' ? `${(s.last_naturalness*100).toFixed(0)}%（仅观察）` : '待发声'))
    + ` · 观察及纠错记录 ${ns.dpo_records_count ?? 0} 条`;
  const sem = ns.semantic_engine || { backend: 'countsketch_fallback_16d', output_dim: 16, dtype: 'Hash16' };
  const conf = ns.conformal || {};
  const dormantPct = ((ns.dormant_ratio ?? 0) * 100).toFixed(1);
  document.getElementById('jepaBox').innerHTML = `
    <span class="k">服务模型 / 参数</span><span>${s.total_neural_networks ?? "未知"} 个 / ${s.total_neural_params?.toLocaleString() ?? "未知"} 参数</span>
    <span class="k">模型调用（进程内近 24 小时）</span><span>尝试 ${cost.attempts ?? '未知'} 次 · 失败 ${cost.failed ?? '未知'} 次 · 取消 ${cost.abandoned ?? '未知'} 次</span>
    <span class="k">已报告 token</span><span>输入 ${cost.input_tokens ?? '未知'}（缺 ${cost.missing_input ?? '未知'} 次）· 输出 ${cost.output_tokens ?? '未知'}（缺 ${cost.missing_output ?? '未知'} 次）</span>
    <span class="k">聊天回复</span><span>空正文 ${incidence(cost.empty_content, cost.reply_attempts)} · 长度截断 ${cost.truncated ?? '未知'} 次</span>
    <span class="k">已报告推理用量</span><span>${cost.reasoning_tokens ?? '未知'} token · 耗尽输出额度 ${incidence(cost.reasoning_exhausted, cost.reasoning_checked)}</span>
    <span class="k">模型请求重试</span><span>${cost.retries ?? '未知'} 次 · 恢复 ${cost.retry_succeeded ?? '未知'} 次 · 累计 ${cost.retry_duration_ms ?? '未知'} ms</span>
    <span class="k">只读复评</span><span>${s.read_only_audit?.reviewed ?? '未知'} 次 · 模型一致率 ${ratio(s.read_only_audit?.agreement)}</span>
    <span class="k">多语言静态词向量</span><span>${sem.backend} · ${sem.output_dim}d (${sem.dtype})</span>
    <span class="k">共形诊断 / 决策记录</span><span>α=${conf.current_alpha_t?.toFixed(2) ?? '未知'} · 覆盖=${ratio(conf.empirical_coverage)} · 埋点 ${ns.propensity_logged ?? 0} 条</span>
    <span class="k">可塑性 / ReDo 休眠比</span><span>休眠 ${dormantPct}% · 已回收 ${ns.total_recycled_neurons ?? 0} 个神经元</span>
    <span class="k">神经表达物理控制</span><span>${prosTxt}</span>
    <span class="k">话轮等待（全局最近一次）</span><span>${waitTxt}</span>
    <span class="k">自然度观察 / 反馈记录</span><span>${natTxt}</span>
    <span class="k">已确认首句（对照不参与学习）</span><span>${comparisonTxt}</span>
    <span class="k">海马体 Hopfield 记忆</span><span>${ns.hopfield_memories ?? 0} 条 · 召回 ${ns.hopfield_recalls ?? 0} 次 (v${ns.hopfield_version ?? 1})</span>
    <span class="k">多巴胺价值 / 好奇心</span><span>V=${(ns.critic_value ?? 0).toFixed(2)} · 好奇心=${(ns.critic_curiosity ?? 0).toFixed(2)} · 效价=${aff.valence.toFixed(2)}</span>
    <span class="k">Set-Attention 焦点</span><span>${attnTxt}</span>
    <span class="k">双塔开放路由 / 预取</span><span>${routeTxt} · 预取 ${(ns.router_prefetches ?? 0) + (ns.bi_router_prefetches ?? 0)} 次</span>
    <span class="k">睡眠巩固 / L1闭嘴 / L2</span><span>第 ${ns.sleep_cycles ?? 0} 轮 · ${s.metrics.glances_ignored} / ${s.metrics.thoughts_run}</span>`;
  const hb = document.getElementById('hopfieldBox');
  const hits = s.last_hopfield_recall?.hits || [];
  if (hits.length > 0) {
    hb.textContent = '最近联想召回：' + hits.map(h => `[${h.key_tag} ${(h.attention_weight*100).toFixed(0)}%] ${h.text.slice(0, 28)}`).join(' ｜ ');
  } else {
    hb.textContent = '海马体待命中：记笔记或聊到过往经历时会自动按潜态联想召回。';
  }
  document.getElementById('hostBox').innerHTML = `
    <span class="k">CPU / 内存 / 磁盘</span><span>${s.host.cpu_percent.toFixed(0)}% / ${s.host.mem_used_percent.toFixed(0)}% / ${s.host.disk_max_used_percent.toFixed(0)}%</span>`;
  renderUnknown(s.unknown_deliveries || []);
  const reml = document.getElementById('remList');
  reml.innerHTML = '';
  for (const rem of s.reminders) {
    const li = document.createElement('li');
    const sp = document.createElement('span');
    const review = rem.review ?? rem.title.startsWith('[自主复查] ');
    const state = rem.fired ? (review ? '已交大脑' : '平台已接收')
      : rem.delivery_failed_at_ms != null ? '投递失败'
      : (s.unknown_deliveries || []).some(x => x.reminder_id === rem.id) ? '结果未知'
      : rem.due_at_ms <= Date.now() ? '到期未确认' : '未到期';
    sp.textContent = '[' + state + '] ' + rem.title;
    const btn = document.createElement('button');
    btn.className = 'secondary';
    btn.textContent = '删';
    btn.onclick = () => delReminder(rem.id);
    li.appendChild(sp);
    li.appendChild(btn);
    reml.appendChild(li);
  }
  const tl = document.getElementById('toolList');
  tl.innerHTML = '';
  const recentTools = [...(s.tool_log || [])].reverse().slice(0, 10);
  if (recentTools.length === 0) {
    const empty = document.createElement('div');
    empty.style.cssText = 'color:var(--muted);font-size:12px;';
    empty.textContent = '芸汐自主查网页、建提醒、记笔记或查服务日志时，动作回执会实时出现在这里。';
    tl.appendChild(empty);
  } else {
    for (const t of recentTools) {
      const div = document.createElement('div');
      div.className = 'brain-item';
      const top = document.createElement('div');
      top.className = 'top';
      const left = document.createElement('span');
      left.className = t.status === 'ok' ? 'tag-silent' : (t.status === 'pending_approval' ? 'tag-warn' : 'tag-speak');
      left.textContent = `${t.tool} [${t.status}]`;
      const right = document.createElement('span');
      right.style.color = 'var(--muted)';
      right.textContent = `${t.duration_ms}ms`;
      top.appendChild(left);
      top.appendChild(right);
      const body = document.createElement('div');
      body.style.fontSize = '11px';
      body.textContent = t.output_summary;
      div.appendChild(top);
      div.appendChild(body);
      tl.appendChild(div);
    }
  }
  const al = document.getElementById('approvalList');
  al.innerHTML = '';
  for (const tk of [...(s.approvals || [])].reverse().slice(0, 6)) {
    const li = document.createElement('li');
    const sp = document.createElement('span');
    sp.textContent = '[' + tk.status + '] ' + tk.tool + ' · ' + tk.impact + ' · ' +
      JSON.stringify(tk.args) + ' · ' + (tk.execution_result || tk.reason);
    li.appendChild(sp);
    if (tk.status === 'pending') {
      const wrap = document.createElement('span');
      wrap.style.display = 'flex';
      wrap.style.gap = '4px';
      const okBtn = document.createElement('button');
      okBtn.textContent = '批准';
      okBtn.onclick = () => resolveApproval(tk.id, 'approve');
      const noBtn = document.createElement('button');
      noBtn.className = 'secondary';
      noBtn.textContent = '拒绝';
      noBtn.onclick = () => resolveApproval(tk.id, 'reject');
      if (tk.can_approve) wrap.appendChild(okBtn);
      wrap.appendChild(noBtn);
      li.appendChild(wrap);
    }
    al.appendChild(li);
  }
}
async function sendRoomMsg(ev) {
  ev.preventDefault();
  const input = document.getElementById('chatInput');
  const text = input.value.trim();
  const image_base64 = pendingImageDataUrl;
  if (!text && !image_base64) return;
  input.value = '';
  clearPendingImage();
  const sender_name = document.getElementById('senderName').value.trim() || '群友';
  const role = document.getElementById('senderRole').value;
  const room = currentRoom, version = roomVersion;
  const res = await fetch('/api/jarvis/rooms/' + encodeURIComponent(room) + '/messages', {
    method: 'POST', headers: headers(),
    body: JSON.stringify({ message_id: messageId(), sender_name, role, text, image_base64 })
  });
  if (res.ok && (await res.json()).queued && room === currentRoom && version === roomVersion) {
    showTurnState('queued');
  }
  refreshAll();
}
async function simulateCrowd() {
  const target = currentRoom.startsWith('room:') ? currentRoom : 'room:crowd-lobby';
  changeRoom(target);
  await fetch('/api/jarvis/rooms/' + encodeURIComponent(target) + '/simulate-crowd', {
    method: 'POST', headers: headers()
  });
  refreshAll();
}
async function createRoom() {
  const title = document.getElementById('newRoomTitle').value.trim();
  if (!title) return;
  const id = 'room:' + Date.now();
  await fetch('/api/jarvis/rooms', { method: 'POST', headers: headers(), body: JSON.stringify({ id, title, member_count: 25 }) });
  document.getElementById('newRoomTitle').value = '';
  changeRoom(id);
  refreshAll();
}
function renderUnknown(rows) {
  const list = document.getElementById('unknownDeliveries');
  list.textContent = rows.length ? '' : '暂无待对账记录';
  for (const row of rows) {
    const li = document.createElement('li');
    const info = document.createElement('span');
    info.textContent = [row.room_id, row.id, row.reminder_id, new Date(row.created_ms).toLocaleString(), row.detail].filter(Boolean).join(' · ');
    const ok = document.createElement('button');
    ok.textContent = '已查到回执';
    ok.onclick = () => reconcile(row, true);
    const fail = document.createElement('button');
    fail.className = 'secondary';
    fail.textContent = '已证实失败';
    fail.onclick = () => reconcile(row, false);
    li.append(info, ok, fail);
    list.appendChild(li);
  }
}
async function reconcile(row, received) {
  if (row.status !== 'unknown') return;
  let mid = null;
  if (received) {
    const raw = prompt('请输入已核对的非零平台消息 ID。只有平台接收记录才能用于确认。');
    if (raw == null) return;
    if (!/^-?[1-9]\d*$/.test(raw.trim()) || Number(raw) < -2147483648 || Number(raw) > 2147483647) {
      alert('平台消息 ID 不合法，保留结果未知'); return;
    }
    mid = Number(raw);
  }
  const conclusion = received ? '平台已接收，消息 ID ' + mid : '已证实失败，不再投递';
  if (!confirm('人工核对 ' + row.room_id + ' / ' + row.id + ' 为“' + conclusion + '”？此操作只登记结果，不发送消息。')) return;
  const res = await fetch('/api/jarvis/outbox/report', {method:'POST',headers:headers(),
    body:JSON.stringify({id:row.id,attempt:row.attempt,status:received?'confirmed':'failed',platform_message_id:mid,detail:'控制台人工核对'})});
  if (!res.ok) alert('结果未保存，请刷新核对');
  refreshAll();
}
async function addReminder() {
  const title = document.getElementById('remTitle').value.trim();
  const in_seconds = parseInt(document.getElementById('remSecs').value, 10) || 60;
  if (!title) return;
  const res = await fetch('/api/jarvis/reminders', { method: 'POST', headers: headers(), body: JSON.stringify({ title, in_seconds }) });
  if (!res.ok) { alert('提醒保存失败'); return; }
  document.getElementById('remTitle').value = '';
  refreshAll();
}
async function delReminder(id) {
  const res = await fetch('/api/jarvis/reminders/' + encodeURIComponent(id), { method: 'DELETE', headers: headers() });
  if (!res.ok || !(await res.json()).removed) alert('未能删除提醒，请核对状态');
  refreshAll();
}
async function resolveApproval(id, action) {
  const res = await fetch('/api/jarvis/approvals/' + encodeURIComponent(id) + '/' + action, { method: 'POST', headers: headers() });
  if (!res.ok) {
    alert('审批未完成，请刷新核对工单状态。' + await res.text());
  } else {
    const out = await res.json();
    if (!out.ok) alert(out.ticket?.execution_result || '工具执行未成功');
  }
  refreshAll();
}
async function trainJepa() {
  const res=await fetch('/api/jarvis/jepa/train', { method: 'POST', headers: headers() });
  if(!res.ok){alert('候选训练或保存失败，当前版本保持不变');return;}
  const report=await res.json();
  alert('已保存社交对照候选，未替换当前版本。合成终测 '+report.goal_checks+' 条，等待独立验收。');
  refreshAll();
}
async function triggerSleep() {
  await fetch('/api/jarvis/neural/sleep', { method: 'POST', headers: headers() });
  refreshAll();
}
async function sendCorrection() {
  const room = roomsCache[currentRoom];
  const target = room?.messages?.find(m => m.role === 'yunxi' && m.id === room.feedback_id);
  if (!target?.id) { alert('本房间没有可纠正的回复'); return; }
  const res = await fetch('/api/jarvis/correction', { method: 'POST', headers: headers(), body: JSON.stringify({ room_id: currentRoom, reply_id: target.id, reason: '主人通过控制台纠正本房间回复' }) });
  if (!res.ok || !(await res.json()).matched) alert('回复已过期或已处理，未生成纠正样本');
  refreshAll();
}
connectSse();
refreshAll();
setInterval(refreshAll, 12000);
</script>
</body>
</html>
"#;
