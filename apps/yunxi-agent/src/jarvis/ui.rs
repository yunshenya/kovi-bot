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
  .msg .meta { font-size: 11px; color: var(--muted); margin-bottom: 3px; }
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
  <div style="display:flex;gap:6px;align-items:center;">
    <input id="tokenInput" type="password" placeholder="Jarvis Token" style="width:165px;padding:5px 8px;font-size:12px;" />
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
      </div>
      <div style="display:flex;gap:6px;">
        <button class="accent" onclick="simulateCrowd()">模拟 30 人高频乱聊</button>
        <button class="secondary" onclick="refreshAll()">刷新</button>
      </div>
    </div>
    <div id="feed"></div>
    <form class="composer" onsubmit="sendRoomMsg(event)">
      <input id="senderName" value="小王" style="width:76px;" title="发言人昵称（可切不同群友）" />
      <select id="senderRole" title="与芸汐的熟络身份">
        <option value="familiar">熟人</option>
        <option value="owner">主人</option>
        <option value="stranger">陌生路人</option>
      </select>
      <input id="chatInput" style="flex:1;min-width:160px;" placeholder="在当前群发句话试试（含 @芸汐 必答；普通话由她自己决定闭嘴还是接话）..." autocomplete="off" />
      <button type="submit">发言</button>
    </form>
  </section>
  <aside class="side-col">
    <div class="card">
      <h2>芸汐脑内实时透明窗（为何闭嘴 / 接话 / 咽回）</h2>
      <div class="brain-list" id="brainList"></div>
    </div>
    <div class="card">
      <h2>12 大纯 Rust 神经网络仪表盘（零提示词工程）</h2>
      <div class="kv" id="jepaBox"></div>
      <div id="hopfieldBox" style="margin-top:8px;font-size:11px;color:var(--muted);"></div>
      <div class="row">
        <button onclick="triggerSleep()">执行睡眠巩固</button>
        <button class="secondary" onclick="trainJepa()">重训社交 JEPA</button>
        <button class="secondary" onclick="refreshAll()">同步</button>
      </div>
    </div>
    <div class="card">
      <h2>云端手脚执行 &amp; Layer 0 高风险审批</h2>
      <div class="brain-list" id="toolList" style="max-height:170px;"></div>
      <ul class="list" id="approvalList" style="margin-top:8px;"></ul>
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
let roomsCache = {};
let es = null;

function headers() { return { 'Content-Type': 'application/json', 'Authorization': 'Bearer ' + token }; }
function saveToken() {
  token = document.getElementById('tokenInput').value.trim();
  localStorage.setItem('jarvis_token', token);
  connectSse();
  refreshAll();
}
function renderFeed() {
  const feed = document.getElementById('feed');
  feed.innerHTML = '';
  const data = roomsCache[currentRoom];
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
    meta.textContent = `${m.sender_name} (${m.role})${layer} · ${new Date(m.at_ms).toLocaleTimeString()}`;
    const body = document.createElement('div');
    body.textContent = m.text;
    div.appendChild(meta);
    div.appendChild(body);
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
  const dot = document.getElementById('sseDot');
  const txt = document.getElementById('sseText');
  if (!token) { dot.className = 'dot err'; txt.textContent = '请填 Token'; return; }
  es = new EventSource('/api/jarvis/events?token=' + encodeURIComponent(token));
  es.onopen = () => { dot.className = 'dot ok'; txt.textContent = 'SSE 在线'; };
  es.onerror = () => { dot.className = 'dot err'; txt.textContent = '重连中'; };
  es.onmessage = () => { refreshAll(); };
}
async function refreshAll() {
  if (!token) return;
  const [stRes, rmRes] = await Promise.all([
    fetch('/api/jarvis/status', { headers: headers() }),
    fetch('/api/jarvis/rooms', { headers: headers() }),
  ]);
  if (!stRes.ok || !rmRes.ok) return;
  const s = await stRes.json();
  const r = await rmRes.json();
  document.getElementById('llmPill').textContent = 'LLM: ' + s.llm.model_name + (s.llm.live ? ' (在线)' : ' (活人离线兜底)');
  roomsCache = {};
  const rl = document.getElementById('roomList');
  rl.innerHTML = '';
  for (const item of r.rooms) {
    roomsCache[item.meta.id] = item;
    const btn = document.createElement('button');
    btn.className = 'room-btn' + (item.meta.id === currentRoom ? ' active' : '');
    btn.onclick = () => { currentRoom = item.meta.id; refreshAll(); };
    btn.innerHTML = `<span>${item.meta.title}</span><span class="room-sub">${item.meta.platform} · ${item.meta.member_count}人 · ${(item.messages||[]).length}条</span>`;
    rl.appendChild(btn);
  }
  if (!roomsCache[currentRoom] && r.rooms.length > 0) currentRoom = r.rooms[0].meta.id;
  renderFeed();
  renderBrain(r.brain_log);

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
  const natTxt = typeof s.last_naturalness === 'number'
    ? `${(s.last_naturalness*100).toFixed(0)}% · DPO样本 ${ns.dpo_records_count ?? 0} 条`
    : `DPO样本 ${ns.dpo_records_count ?? 0} 条`;
  const sem = ns.semantic_engine || { backend: 'countsketch_fallback_16d', output_dim: 16, dtype: 'Hash16' };
  const conf = ns.conformal || { current_alpha_t: 0.1, empirical_coverage: 0.9 };
  const dormantPct = ((ns.dormant_ratio ?? 0) * 100).toFixed(1);
  document.getElementById('jepaBox').innerHTML = `
    <span class="k">总神经网络 / 总参数</span><span>${s.total_neural_networks || 13} 个纯 Rust 网络 / ${(s.total_neural_params || 0).toLocaleString()} 参数</span>
    <span class="k">多语言静态词向量</span><span>${sem.backend} · ${sem.output_dim}d (${sem.dtype})</span>
    <span class="k">共形 ACI / 概率埋点</span><span>α=${(conf.current_alpha_t ?? 0.1).toFixed(2)} · 覆盖=${((conf.empirical_coverage ?? 0.9)*100).toFixed(0)}% · 埋点 ${ns.propensity_logged ?? 0} 条</span>
    <span class="k">可塑性 / ReDo 休眠比</span><span>休眠 ${dormantPct}% · 已回收 ${ns.total_recycled_neurons ?? 0} 个神经元</span>
    <span class="k">神经表达物理控制</span><span>${prosTxt}</span>
    <span class="k">自然度评判 / 权重沉淀</span><span>${natTxt}</span>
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
  const reml = document.getElementById('remList');
  reml.innerHTML = '';
  for (const rem of s.reminders) {
    const li = document.createElement('li');
    const sp = document.createElement('span');
    sp.textContent = (rem.fired ? '[已响] ' : '[待响] ') + rem.title;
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
    sp.textContent = `[${tk.status}] ${tk.tool}: ${tk.reason}`;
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
      wrap.appendChild(okBtn);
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
  if (!text) return;
  input.value = '';
  const sender_name = document.getElementById('senderName').value.trim() || '群友';
  const role = document.getElementById('senderRole').value;
  await fetch('/api/jarvis/rooms/' + encodeURIComponent(currentRoom) + '/messages', {
    method: 'POST', headers: headers(),
    body: JSON.stringify({ sender_name, role, text })
  });
  refreshAll();
}
async function simulateCrowd() {
  const target = currentRoom.startsWith('room:') ? currentRoom : 'room:crowd-lobby';
  currentRoom = target;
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
  currentRoom = id;
  refreshAll();
}
async function addReminder() {
  const title = document.getElementById('remTitle').value.trim();
  const in_seconds = parseInt(document.getElementById('remSecs').value, 10) || 60;
  if (!title) return;
  await fetch('/api/jarvis/reminders', { method: 'POST', headers: headers(), body: JSON.stringify({ title, in_seconds }) });
  document.getElementById('remTitle').value = '';
  refreshAll();
}
async function delReminder(id) {
  await fetch('/api/jarvis/reminders/' + encodeURIComponent(id), { method: 'DELETE', headers: headers() });
  refreshAll();
}
async function resolveApproval(id, action) {
  await fetch('/api/jarvis/approvals/' + encodeURIComponent(id) + '/' + action, { method: 'POST', headers: headers() });
  refreshAll();
}
async function trainJepa() {
  await fetch('/api/jarvis/jepa/train', { method: 'POST', headers: headers() });
  refreshAll();
}
async function triggerSleep() {
  await fetch('/api/jarvis/neural/sleep', { method: 'POST', headers: headers() });
  refreshAll();
}
async function sendCorrection() {
  await fetch('/api/jarvis/correction', { method: 'POST', headers: headers(), body: JSON.stringify({ room_id: currentRoom, reason: '主人通过群聊控制台纠正并失效本群自主习惯' }) });
  refreshAll();
}
connectSse();
refreshAll();
setInterval(refreshAll, 12000);
</script>
</body>
</html>
"#;
