// SPDX-License-Identifier: GPL-3.0-only
//! 嵌入式单文件 Jarvis Web 控制台（零外部 CDN 依赖，HTTP + SSE 实时推送）。

pub const JARVIS_INDEX_HTML: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>芸汐 · Jarvis 控制台</title>
<style>
  :root {
    --bg: #0b101b; --panel: #131b2c; --border: #24314a;
    --text: #e6eefb; --muted: #8ea1be; --accent: #56b6f7;
    --ok: #38d39f; --warn: #f5b942; --err: #f26d6d;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    background: var(--bg); color: var(--text); height: 100vh; display: flex; flex-direction: column;
  }
  header {
    display: flex; align-items: center; justify-content: space-between; gap: 12px;
    padding: 12px 18px; border-bottom: 1px solid var(--border); background: var(--panel);
  }
  header h1 { margin: 0; font-size: 16px; font-weight: 600; letter-spacing: 0.4px; }
  .pill {
    display: inline-flex; align-items: center; gap: 6px; padding: 3px 10px;
    border-radius: 999px; font-size: 12px; border: 1px solid var(--border); color: var(--muted);
  }
  .dot { width: 8px; height: 8px; border-radius: 50%; background: var(--warn); }
  .dot.ok { background: var(--ok); }
  .dot.err { background: var(--err); }
  main { flex: 1; display: grid; grid-template-columns: 1.5fr 1fr; min-height: 0; }
  @media (max-width: 900px) { main { grid-template-columns: 1fr; } }
  .chat-col { display: flex; flex-direction: column; border-right: 1px solid var(--border); min-height: 0; }
  #feed { flex: 1; overflow-y: auto; padding: 16px; display: flex; flex-direction: column; gap: 10px; }
  .msg {
    max-width: 82%; padding: 10px 14px; border-radius: 12px; line-height: 1.5; font-size: 14px;
    border: 1px solid var(--border); background: var(--panel); white-space: pre-wrap;
  }
  .msg.owner { align-self: flex-end; background: #193152; border-color: #2b4e7c; }
  .msg.alert { align-self: stretch; max-width: 100%; border-color: var(--warn); background: #261e12; }
  .msg .meta { font-size: 11px; color: var(--muted); margin-bottom: 4px; }
  .composer {
    display: flex; gap: 8px; padding: 12px 16px; border-top: 1px solid var(--border); background: var(--panel);
  }
  input, button {
    font: inherit; color: var(--text); background: #0e1625; border: 1px solid var(--border);
    border-radius: 8px; padding: 8px 12px;
  }
  input:focus { outline: 1px solid var(--accent); }
  button { cursor: pointer; background: #1c3556; border-color: #2d5587; font-weight: 500; }
  button:hover { background: #254673; }
  button.secondary { background: #162033; border-color: var(--border); }
  button.danger { background: #461b22; border-color: #7c2d39; }
  .side-col { overflow-y: auto; padding: 14px; display: flex; flex-direction: column; gap: 12px; }
  .card {
    background: var(--panel); border: 1px solid var(--border); border-radius: 10px; padding: 12px;
  }
  .card h2 { margin: 0 0 8px 0; font-size: 13px; color: var(--accent); text-transform: uppercase; letter-spacing: 0.6px; }
  .kv { display: grid; grid-template-columns: 1fr auto; gap: 6px 10px; font-size: 13px; }
  .kv .k { color: var(--muted); }
  .row { display: flex; gap: 6px; margin-top: 8px; }
  .row input { flex: 1; min-width: 0; font-size: 13px; padding: 6px 8px; }
  .row button { font-size: 12px; padding: 6px 10px; }
  ul.list { list-style: none; margin: 6px 0 0 0; padding: 0; display: flex; flex-direction: column; gap: 6px; font-size: 12px; }
  ul.list li {
    display: flex; justify-content: space-between; align-items: center; gap: 8px;
    padding: 6px 8px; border-radius: 6px; background: #0e1625; border: 1px solid var(--border);
  }
  .badge-ok { color: var(--ok); }
  .badge-err { color: var(--err); }
</style>
</head>
<body>
<header>
  <div style="display:flex;align-items:center;gap:10px;">
    <h1>芸汐 · Jarvis 无 QQ 服务器控制台</h1>
    <span class="pill"><span id="sseDot" class="dot"></span><span id="sseText">连接中</span></span>
    <span class="pill" id="llmPill">LLM: --</span>
  </div>
  <div style="display:flex;gap:8px;align-items:center;">
    <input id="tokenInput" type="password" placeholder="Jarvis Token" style="width:180px;padding:5px 8px;font-size:12px;" />
    <button class="secondary" onclick="saveToken()">连接</button>
    <button class="danger" onclick="sendCorrection()">纠正习惯</button>
  </div>
</header>
<main>
  <section class="chat-col">
    <div id="feed"></div>
    <form class="composer" onsubmit="sendChat(event)">
      <input id="chatInput" placeholder="直接对芸汐说话（例如：汇报服务器状态 / 帮我盯着服务）..." autocomplete="off" />
      <button type="submit">发送</button>
    </form>
  </section>
  <aside class="side-col">
    <div class="card">
      <h2>宿主机 &amp; 服务健康</h2>
      <div class="kv" id="hostBox"></div>
    </div>
    <div class="card">
      <h2>INTACT-JEPA 世界模型 &amp; 三层仲裁</h2>
      <div class="kv" id="jepaBox"></div>
      <div class="row">
        <button onclick="trainJepa()">训练 / 更新 INTACT-JEPA</button>
        <button class="secondary" onclick="refreshStatus()">刷新状态</button>
      </div>
    </div>
    <div class="card">
      <h2>URL 探活监控</h2>
      <ul class="list" id="urlList"></ul>
      <div class="row">
        <input id="newUrl" placeholder="https://example.com/health" />
        <button onclick="addUrl()">添加</button>
      </div>
    </div>
    <div class="card">
      <h2>独立定时提醒（无人说话也会准点触发）</h2>
      <ul class="list" id="remList"></ul>
      <div class="row">
        <input id="remTitle" placeholder="提醒内容" />
        <input id="remSecs" type="number" min="5" value="60" style="max-width:74px;" title="多少秒后触发" />
        <button onclick="addReminder()">定闹钟</button>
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
let es = null;

function headers() {
  return { 'Content-Type': 'application/json', 'Authorization': 'Bearer ' + token };
}
function saveToken() {
  token = document.getElementById('tokenInput').value.trim();
  localStorage.setItem('jarvis_token', token);
  connectSse();
  refreshStatus();
}
function appendMsg(role, title, text) {
  const feed = document.getElementById('feed');
  const div = document.createElement('div');
  div.className = 'msg ' + role;
  const meta = document.createElement('div');
  meta.className = 'meta';
  meta.textContent = title + ' · ' + new Date().toLocaleTimeString();
  const body = document.createElement('div');
  body.textContent = text;
  div.appendChild(meta);
  div.appendChild(body);
  feed.appendChild(div);
  feed.scrollTop = feed.scrollHeight;
}
function connectSse() {
  if (es) es.close();
  const dot = document.getElementById('sseDot');
  const txt = document.getElementById('sseText');
  if (!token) { dot.className = 'dot err'; txt.textContent = '请填 Token'; return; }
  es = new EventSource('/api/jarvis/events?token=' + encodeURIComponent(token));
  es.onopen = () => { dot.className = 'dot ok'; txt.textContent = 'SSE 在线'; };
  es.onerror = () => { dot.className = 'dot err'; txt.textContent = '重连中'; };
  es.onmessage = (ev) => {
    try {
      const data = JSON.parse(ev.data);
      if (data.kind === 'reply') appendMsg('yunxi', '芸汐 (' + data.layer + ')', data.text);
      else if (data.kind === 'signal') appendMsg('alert', '世界传感器 · ' + data.signal_kind, data.text);
      else if (data.kind === 'info') appendMsg('yunxi', '系统', data.text);
      refreshStatus();
    } catch (_) {}
  };
}
async function refreshStatus() {
  if (!token) return;
  const res = await fetch('/api/jarvis/status', { headers: headers() });
  if (!res.ok) return;
  const s = await res.json();
  document.getElementById('llmPill').textContent = 'LLM: ' + s.llm.model_name + (s.llm.live ? ' (在线)' : ' (离线兜底)');
  const svcs = Object.entries(s.host.services || {}).map(([k,v]) => `${k}:${v}`).join(', ') || '无';
  document.getElementById('hostBox').innerHTML = `
    <span class="k">CPU / 负载(1m)</span><span>${s.host.cpu_percent.toFixed(1)}% / ${s.host.load_avg_1m.toFixed(2)}</span>
    <span class="k">内存占用</span><span>${s.host.mem_used_percent.toFixed(1)}%</span>
    <span class="k">最高磁盘占用</span><span>${s.host.disk_max_used_percent.toFixed(1)}%</span>
    <span class="k">Systemd 服务</span><span>${svcs}</span>`;
  document.getElementById('jepaBox').innerHTML = `
    <span class="k">模型参数 / 版本</span><span>${s.jepa.param_count} / v${s.jepa.model_version}</span>
    <span class="k">最新潜空间意外度</span><span>${s.jepa.last_surprise.toFixed(4)} (熟悉度 ${(s.jepa.last_familiarity*100).toFixed(0)}%)</span>
    <span class="k">累计世界转移样本</span><span>${s.jepa.collected_transitions}</span>
    <span class="k">L0反射 / L1习惯 / L2深思</span><span>${s.metrics.reflex_triggers} / ${s.metrics.layer1_autonomous} / ${s.metrics.thoughts_run}</span>
    <span class="k">心情 / 精力</span><span>${s.self_state.mood} / ${(s.self_state.energy*100).toFixed(0)}%</span>`;
  const ul = document.getElementById('urlList');
  ul.innerHTML = '';
  for (const u of s.urls) {
    const li = document.createElement('li');
    li.innerHTML = `<span style="overflow:hidden;text-overflow:ellipsis;">${u.url}</span><span class="${u.ok?'badge-ok':'badge-err'}">${u.ok?('HTTP '+u.status_code+' · '+u.latency_ms+'ms'):(u.error||'DOWN')}</span>`;
    ul.appendChild(li);
  }
  const rl = document.getElementById('remList');
  rl.innerHTML = '';
  for (const r of s.reminders) {
    const li = document.createElement('li');
    const dueStr = new Date(r.due_at_ms).toLocaleTimeString();
    li.innerHTML = `<span>${r.fired?'[已响] ':'[待响] '}${r.title} (${dueStr})</span><button class="secondary" onclick="delReminder('${r.id}')">删</button>`;
    rl.appendChild(li);
  }
}
async function sendChat(ev) {
  ev.preventDefault();
  const input = document.getElementById('chatInput');
  const text = input.value.trim();
  if (!text) return;
  input.value = '';
  appendMsg('owner', '主人', text);
  const res = await fetch('/api/jarvis/chat', { method: 'POST', headers: headers(), body: JSON.stringify({ text }) });
  if (res.ok) {
    const data = await res.json();
    if (!es && data.reply) appendMsg('yunxi', '芸汐', data.reply);
    refreshStatus();
  }
}
async function addUrl() {
  const url = document.getElementById('newUrl').value.trim();
  if (!url) return;
  await fetch('/api/jarvis/sensors/urls', { method: 'POST', headers: headers(), body: JSON.stringify({ url }) });
  document.getElementById('newUrl').value = '';
  refreshStatus();
}
async function addReminder() {
  const title = document.getElementById('remTitle').value.trim();
  const in_seconds = parseInt(document.getElementById('remSecs').value, 10) || 60;
  if (!title) return;
  await fetch('/api/jarvis/reminders', { method: 'POST', headers: headers(), body: JSON.stringify({ title, in_seconds }) });
  document.getElementById('remTitle').value = '';
  refreshStatus();
}
async function delReminder(id) {
  await fetch('/api/jarvis/reminders/' + encodeURIComponent(id), { method: 'DELETE', headers: headers() });
  refreshStatus();
}
async function trainJepa() {
  const res = await fetch('/api/jarvis/jepa/train', { method: 'POST', headers: headers() });
  if (res.ok) {
    const r = await res.json();
    appendMsg('yunxi', 'INTACT-JEPA 训练完成', `参数=${r.param_count}, 直出准确率=${(r.val_direct_intent_accuracy*100).toFixed(1)}%, 目标直出=${(r.val_goal_direct_accuracy*100).toFixed(1)}%, 意外度分离=${r.surprise_separation_ratio.toFixed(1)}x, 延迟P99=${r.direct_inference_p99_us}us`);
    refreshStatus();
  }
}
async function sendCorrection() {
  await fetch('/api/jarvis/correction', { method: 'POST', headers: headers(), body: JSON.stringify({ reason: '主人通过控制台手动纠正并失效当前习惯' }) });
  appendMsg('yunxi', '系统', '已执行主人纠正：当前空间自主习惯与缓存已立即失效。');
  refreshStatus();
}
connectSse();
refreshStatus();
setInterval(refreshStatus, 10000);
</script>
</body>
</html>
"#;
