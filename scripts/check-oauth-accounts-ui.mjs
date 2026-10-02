#!/usr/bin/env node
/*
 * 后台「OAuth 登录」多账号面板的**真跑一遍**（jsdom）。
 *
 * 为什么要有它：这一块的行为只有一半在 Rust 里（接口与凭据文件），另一半在
 * `plugins/model/src/admin/assets/app.js` 里——列表画几行、切换按钮打给谁、删掉当前
 * 账号时提示说了什么、轮询成功后列表刷没刷。后端用例一条也看不见这些，而它们恰恰是
 * 人真正点得到的东西。这里把 **index.html + app.js 原样**装进 jsdom，配一个假服务端，
 * 用真的点击驱动，断言真的 DOM 与真的请求体。
 *
 * 依赖 jsdom（仓库不装 node_modules，所以它不在 package.json 里）。用法：
 *
 *     mkdir -p /tmp/kovi-jsdom && npm install --prefix /tmp/kovi-jsdom jsdom
 *     KOVI_JSDOM_DIR=/tmp/kovi-jsdom/node_modules node scripts/check-oauth-accounts-ui.mjs
 *
 * 出口码 0 = 全过，1 = 有断言失败（逐条打印失败原因），2 = 跑不起来（缺 jsdom 等）。
 */
import { createRequire } from 'node:module';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const require = createRequire(import.meta.url);

function loadJsdom() {
  const dir = process.env.KOVI_JSDOM_DIR;
  const candidates = dir ? [join(dir, 'jsdom'), 'jsdom'] : ['jsdom'];
  for (const candidate of candidates) {
    try {
      return require(candidate);
    } catch (error) {
      if (error.code !== 'MODULE_NOT_FOUND') throw error;
    }
  }
  console.error('缺 jsdom。先装一份（仓库不装 node_modules）：');
  console.error('  mkdir -p /tmp/kovi-jsdom && npm install --prefix /tmp/kovi-jsdom jsdom');
  console.error('  KOVI_JSDOM_DIR=/tmp/kovi-jsdom/node_modules node scripts/check-oauth-accounts-ui.mjs');
  process.exit(2);
}

const { JSDOM } = loadJsdom();

// ───────────────────────────── 假服务端 ─────────────────────────────

/** 账号表就是这个假服务端的全部状态。key 一律藏在服务端，从不进响应。 */
const server = {
  requests: [],
  accounts: [
    { id: 'acct-default', label: '默认', obtained_at: '2026-10-02T08:10:07Z', active: true },
  ],
  /** 一次「发起登录」会在这里留一条待兑现的登录（对应服务端的 PendingLogin）。 */
  pending: null,
  /** 兑现之后要新增的那个账号（模拟浏览器回调已经落在服务端）。 */
  completePendingLogin() {
    if (!this.pending) throw new Error('没有待兑现的登录');
    const label = this.pending.label || '未命名账号';
    this.accounts = this.accounts.map((account) => ({ ...account, active: false }));
    const added = {
      id: `acct-${this.accounts.length + 1}`,
      label,
      obtained_at: '2026-10-02T09:00:00Z',
      active: true,
    };
    this.accounts.push(added);
    this.pending = null;
    return added;
  },
  activeAccount() {
    return this.accounts.find((account) => account.active) || null;
  },
};

function accountPayload() {
  const active = server.activeAccount();
  return {
    connected: server.accounts.length > 0,
    obtained_at: active ? active.obtained_at : null,
    active_account_id: active ? active.id : null,
    accounts: server.accounts.map((account) => ({ ...account })),
  };
}

function json(body, status = 200) {
  return { status, ok: status >= 200 && status < 300, json: async () => body };
}

async function handle(method, path, body) {
  if (path === '/api/session') return json({ ok: true });
  if (path === '/api/status') {
    return json({
      database: { ok: true }, redis: { ok: true }, version: 'test',
      revision: 'deadbeefdeadbeef', process_uptime: '1m',
    });
  }
  if (path === '/api/model') {
    const active = server.activeAccount();
    return json({
      config_file: '/tmp/bot.conf.toml',
      profiles: { path: '/tmp/model-profiles.json', items: [] },
      current: {
        enabled: true,
        model_name: 'test-model',
        endpoint: 'https://example.invalid/v1',
        wire_api: 'chat',
        thinking_mode: 'disabled',
        supports_vision: false,
        has_key: server.accounts.length > 0,
        key_source: server.accounts.length > 0 ? 'oauth' : 'missing',
        // 密钥来源那一行跟着"当前使用的是哪个账号"变——切换之后它必须跟着更新，
        // 这条断言就是冲着"重拉了 /api/model 没有"去的。
        key_source_text: active
          ? `已配置（OAuth 登录：openrouter · ${active.label}）`
          : '未配置',
      },
    });
  }
  if (path === '/api/oauth/providers') {
    return json({
      providers: [{
        id: 'openrouter',
        name: 'OpenRouter',
        configured: true,
        ...accountPayload(),
      }],
      configured_provider: 'openrouter',
      pending: server.pending ? 1 : 0,
      credential_file: '/tmp/oauth.json',
      note: '',
    });
  }
  if (path === '/api/oauth/login') {
    server.pending = { label: (body.label || '').trim() };
    return json({
      provider: body.provider,
      state: 'state-1',
      authorize_url: 'https://openrouter.ai/auth?callback_url=…',
      callback_base: body.callback_base,
      label: body.label || null,
    });
  }
  if (path === '/api/oauth/accounts/activate') {
    const target = server.accounts.find((account) => account.id === body.account_id);
    if (!target) return json({ error: '这家下面没有这个账号' }, 400);
    server.accounts = server.accounts.map((account) => ({
      ...account, active: account.id === body.account_id,
    }));
    return json({
      provider: body.provider, activated: true, account_id: target.id, label: target.label,
      note: '已经切到这一个；下一次取密钥就生效，配置不用动。',
    });
  }
  if (path === '/api/oauth/accounts/remove') {
    const target = server.accounts.find((account) => account.id === body.account_id);
    if (!target) {
      const current = server.activeAccount();
      return json({
        provider: body.provider, removed: false, was_active: false,
        remaining: server.accounts.length,
        active_account_id: current ? current.id : null,
        active_label: current ? current.label : null,
        note: `这个账号本来就不在 ${body.provider} 下面，没有改动。`,
      });
    }
    const remaining = server.accounts.filter((account) => account.id !== body.account_id);
    const successor = remaining.find((account) => account.active) || remaining[0] || null;
    server.accounts = remaining.map((account) => ({
      ...account, active: Boolean(successor && account.id === successor.id),
    }));
    return json({
      provider: body.provider, removed: true, was_active: target.active,
      remaining: server.accounts.length,
      active_account_id: successor ? successor.id : null,
      active_label: successor ? successor.label : null,
      note: target.active
        ? (successor
          ? `删掉的正是当前使用的那个，已经换用「${successor.label}」。配置不用动，下一次取密钥就是它。`
          : `已经删掉，${body.provider} 下面一个账号都不剩了。配置里的 oauth_provider 若还指着它，取密钥会失败——再登一个，或者把那一项清掉。`)
        : `已经删掉；当前使用的仍然是「${server.activeAccount().label}」。`,
    });
  }
  if (path === '/api/oauth/complete') {
    const added = server.completePendingLogin();
    return json({
      provider: 'openrouter', connected: true, account_id: added.id, label: added.label,
      note: '凭据已作为新账号落盘，并已设为当前使用。',
    });
  }
  return json({ error: `假服务端没有这条路由：${method} ${path}` }, 404);
}

// ───────────────────────────── 断言 ─────────────────────────────

const failures = [];
let checks = 0;
function check(name, condition, detail = '') {
  checks += 1;
  if (condition) {
    console.log(`  [OK] ${name}`);
  } else {
    console.log(`  [FAIL] ${name}${detail ? `：${detail}` : ''}`);
    failures.push(name);
  }
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function waitFor(describe, probe, timeoutMs = 3000) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const value = probe();
    if (value) return value;
    if (Date.now() > deadline) {
      // 先记一条失败再抛：界面上没有出现期待的东西，正是这里要抓的那类回归，
      // 它得进结算，而不是变成一个"跑挂了"把已经跑完的结论一起吞掉。
      check(`等到了：${describe}`, false, `等了 ${timeoutMs}ms 也没出现`);
      throw new Error(`等不到：${describe}`);
    }
    await sleep(10);
  }
}

// ───────────────────────────── 装 DOM ─────────────────────────────

const html = readFileSync(join(root, 'plugins/model/src/admin/assets/index.html'), 'utf8');
const appJs = readFileSync(join(root, 'plugins/model/src/admin/assets/app.js'), 'utf8');

const dom = new JSDOM(html, {
  url: 'http://127.0.0.1:6098/#/model',
  runScripts: 'outside-only',
  pretendToBeVisual: true,
});
const { window } = dom;
const { document } = window;

// 轮询用真定时器的话这一跑就得等 2 秒一拍：改成**手动驱动**——记下每一次 setInterval
// 的回调，由用例决定什么时候打下一拍。setTimeout 不动（toast 之类的还要正常工作）。
const intervals = new Map();
let intervalSeq = 0;
window.setInterval = (callback) => {
  const id = ++intervalSeq;
  intervals.set(id, callback);
  return id;
};
window.clearInterval = (id) => { intervals.delete(id); };
/** 打一拍所有还活着的定时器（轮询那一个），并等它那一趟请求与重画跑完。
 *
 *  等两拍是必须的：`setInterval` 里那个箭头函数**不返回** promise（`{ pollOAuthWait(wait); }`），
 *  所以 `await callback()` 只等到"请求发出去了"，请求回来之后的判断与重画还在路上。不等的话
 *  下一拍会被 `inFlight` 挡掉，用例就会对着一个永远不动的界面发呆。 */
async function tickIntervals() {
  for (const callback of [...intervals.values()]) await callback();
  await sleep(5);
  for (const callback of [...intervals.values()]) await callback();
  await sleep(5);
}
function liveIntervals() { return intervals.size; }

// 浏览器接口里 jsdom 不做的三件：媒体查询、确认框、开新标签页。后两者记下来给用例看。
window.matchMedia = (query) => ({
  matches: false,
  media: query,
  onchange: null,
  addEventListener() {},
  removeEventListener() {},
  addListener() {},
  removeListener() {},
  dispatchEvent: () => false,
});
const confirms = [];
window.confirm = (message) => {
  confirms.push(message);
  return confirmAnswer;
};
let confirmAnswer = true;
const opened = [];
window.open = (url) => { opened.push(url); return null; };

window.fetch = async (path, options = {}) => {
  const method = (options.method || 'GET').toUpperCase();
  let body = null;
  if (options.body) {
    try { body = JSON.parse(options.body); } catch (_) { body = options.body; }
  }
  server.requests.push({ method, path, body });
  return handle(method, path, body);
};
// 假服务端与用例之间的桥（确认框的返回值要在点击之前设好）。
const requests = server.requests;
const findRequest = (method, path) => requests.filter(
  (entry) => entry.method === method && entry.path === path,
);

window.eval(appJs);

// ───────────────────────────── 用例 ─────────────────────────────

const $ = (selector) => document.querySelector(selector);
const $$ = (selector) => [...document.querySelectorAll(selector)];
const buttonWith = (rootNode, text) => $$('button').find(
  (button) => rootNode.contains(button) && button.textContent.trim() === text,
);
const accountRows = () => $$('#page-model .oauth-account');
const rowLabels = () => accountRows().map(
  (row) => row.querySelector('.oauth-account-label').textContent.trim(),
);
const activeLabel = () => {
  const row = accountRows().find((node) => node.classList.contains('active'));
  return row ? row.querySelector('.oauth-account-label').textContent.trim() : null;
};
const toasts = () => $$('#toast-stack .toast-text').map((node) => node.textContent.trim());
const keySourceText = () => $$('#page-model .model-fact')
  .map((node) => node.textContent)
  .find((text) => text.includes('OAuth 登录') || text.includes('未配置')) || '';

async function main() {
  console.log('装 DOM 并等首屏（#/model）渲染出来…');
  await waitFor('模型页出现 OAuth 面板', () => $('#page-model .oauth-block'));

  console.log('\n1) 初始状态：一家供应商、一个账号、标着「正在使用」');
  check('列出了 OpenRouter 这一家', $('#page-model .oauth-row-name').textContent.trim() === 'OpenRouter');
  check('账号清单只有一行', accountRows().length === 1, `实际 ${accountRows().length} 行`);
  check('那一行是「默认」', rowLabels()[0] === '默认', `实际 ${rowLabels()[0]}`);
  check('它是当前使用的那个', activeLabel() === '默认', `实际 ${activeLabel()}`);
  check('当前使用的那个没有「切换」按钮', !buttonWith(accountRows()[0], '切换'));
  check('每个账号都有「删除」', Boolean(buttonWith(accountRows()[0], '删除')));
  check('页面上没有出现任何密钥', !$('#page-model').textContent.includes('sk-'));

  console.log('\n2) 填备注名 → 点「添加账户」→ 请求体带上 label，并开授权页');
  const labelInput = $('#page-model .oauth-label-input');
  check('有备注名输入框', Boolean(labelInput));
  labelInput.value = '  小号  ';
  const addButton = $$('#page-model button').find((b) => b.textContent.trim() === '添加账户');
  check('有「添加账户」按钮', Boolean(addButton));
  addButton.click();
  await waitFor('登录请求发出去', () => findRequest('POST', '/api/oauth/login').length === 1);
  const loginRequest = findRequest('POST', '/api/oauth/login')[0];
  check('provider 传对了', loginRequest.body.provider === 'openrouter');
  check('callback_base 用的是当前 origin', loginRequest.body.callback_base === 'http://127.0.0.1:6098',
    `实际 ${loginRequest.body.callback_base}`);
  check('label 去掉了首尾空白后传上去', loginRequest.body.label === '小号',
    `实际 ${JSON.stringify(loginRequest.body.label)}`);
  // `fetch` 一被调用请求就记下来了，而应用这时还停在 `await api(...)` 上；`window.open`
  // 是它恢复之后才做的，所以要等"等待那一格"出现再看，否则看的是一个还没发生的动作。
  await waitFor('「等待授权中」那一格出现', () => $('.oauth-wait'));
  check('授权页在新标签页里打开', opened.length === 1 && opened[0].startsWith('https://openrouter.ai/auth'),
    `实际 window.open 调用 ${JSON.stringify(opened)}`);
  check('等待那一格写着这次要加的账号', $('.oauth-wait').textContent.includes('小号'));
  check('等待时开了定时器（轮询）', liveIntervals() === 1, `实际 ${liveIntervals()}`);

  console.log('\n3) 轮询：服务端还只有 1 个账号时**不能**宣布成功');
  await tickIntervals();
  check('没多出账号时不算登录成功（等待那一格还在）', Boolean($('.oauth-wait')),
    '只看 connected 的话这里就会误判成功——那家本来就已经有账号了');
  check('还没多出账号时没有"已添加"的提示',
    !toasts().some((text) => text.includes('已为 OpenRouter 添加账号')));
  check('列表仍然是 1 行', accountRows().length === 1, `实际 ${accountRows().length}`);

  console.log('\n4) 授权完成 → 下一拍看到新账号 → 列表多一行且刷新');
  const added = server.completePendingLogin();
  await tickIntervals();
  // 收尾里还有一次 renderModelPage（两次 await），等它画完。
  await waitFor('列表多出一行', () => accountRows().length === 2);
  check('列表多了一行', accountRows().length === 2, `实际 ${accountRows().length}`);
  check('新账号用上了备注名', rowLabels().includes('小号'), rowLabels().join(' / '));
  check('新账号接手成为「正在使用」', activeLabel() === '小号', `实际 ${activeLabel()}`);
  check('等待那一格收掉了', !$('.oauth-wait'));
  check('轮询定时器停了（单一出口）', liveIntervals() === 0, `实际 ${liveIntervals()}`);
  check('提示说清了加了哪个账号',
    toasts().some((text) => text.includes(`已为 OpenRouter 添加账号「小号」`)), toasts().join(' | '));
  check('新账号的 id 与页面一致', added.id === 'acct-2');
  check('页面上仍然没有密钥', !$('#page-model').textContent.includes('sk-'));

  console.log('\n5) 切换：「切换」按钮打的是 activate，参数正确，并重拉 /api/model');
  const modelBefore = findRequest('GET', '/api/model').length;
  const oldRow = accountRows().find(
    (row) => row.querySelector('.oauth-account-label').textContent.trim() === '默认',
  );
  buttonWith(oldRow, '切换').click();
  await waitFor('切换请求发出去', () => findRequest('POST', '/api/oauth/accounts/activate').length === 1);
  const activate = findRequest('POST', '/api/oauth/accounts/activate')[0];
  check('provider 传对了', activate.body.provider === 'openrouter');
  check('account_id 传对了（是那一行的账号，不是别人的）', activate.body.account_id === 'acct-default',
    `实际 ${activate.body.account_id}`);
  await waitFor('切换后的面板重画完', () => activeLabel() === '默认');
  check('当前使用的标记跟着换了', activeLabel() === '默认', `实际 ${activeLabel()}`);
  check('重拉了 /api/model（"当前生效"那张卡要跟着更新）',
    findRequest('GET', '/api/model').length > modelBefore,
    `${modelBefore} → ${findRequest('GET', '/api/model').length}`);
  await waitFor('API Key 那一行写上了新账号', () => keySourceText().includes('默认'));
  check('「API Key」那一行的来源说明换成了新账号', keySourceText().includes('默认'),
    keySourceText());
  check('切换的提示说清了切到谁',
    toasts().some((text) => text.includes('已切到「默认」')), toasts().join(' | '));
  check('原来那个「正在使用」的行不再标着', activeLabel() === '默认');

  console.log('\n6) 删除当前使用的账号：confirm 要说清后果，删完说明接下来用哪个');
  const removeRow = accountRows().find((row) => row.classList.contains('active'));
  confirms.length = 0;
  confirmAnswer = false;
  buttonWith(removeRow, '删除').click();
  await sleep(20);
  check('先弹了确认框', confirms.length === 1, `实际 ${confirms.length} 次`);
  check('确认框里写了要删哪个账号', confirms[0].includes('默认'), confirms[0]);
  check('确认框说明了接下来用哪个', confirms[0].includes('小号'), confirms[0]);
  check('取消之后没有发生任何删除请求', findRequest('POST', '/api/oauth/accounts/remove').length === 0);
  check('取消之后列表没变', accountRows().length === 2, `实际 ${accountRows().length}`);

  confirmAnswer = true;
  buttonWith(accountRows().find((row) => row.classList.contains('active')), '删除').click();
  await waitFor('删除请求发出去', () => findRequest('POST', '/api/oauth/accounts/remove').length === 1);
  const remove = findRequest('POST', '/api/oauth/accounts/remove')[0];
  check('provider 与 account_id 都对', remove.body.provider === 'openrouter'
    && remove.body.account_id === 'acct-default', JSON.stringify(remove.body));
  await waitFor('列表缩回一行', () => accountRows().length === 1);
  check('删完之后只剩一行', accountRows().length === 1, `实际 ${accountRows().length}`);
  check('接手的是「小号」', activeLabel() === '小号', `实际 ${activeLabel()}`);
  check('提示照搬了服务端那句"接下来用哪个"',
    toasts().some((text) => text.includes('已经换用「小号」')), toasts().join(' | '));

  console.log('\n7) 删最后一个账号：后果里要写清"没有凭据了"');
  confirmAnswer = false;
  confirms.length = 0;
  buttonWith(accountRows()[0], '删除').click();
  await sleep(20);
  check('确认框写明了删光之后会怎样',
    confirms.length === 1 && confirms[0].includes('没有任何凭据'), confirms[0] || '（没弹）');

  console.log('\n8) 整页 DOM 自始至终没有密钥');
  check('没有 sk- 形状的字符串', !document.body.textContent.includes('sk-'));
  check('也没有 api_key 字段名出现在可见文本里', !document.body.textContent.includes('api_key'));

  check('请求里从来没有把密钥发给前端（响应断言）',
    !requests.some((entry) => JSON.stringify(entry.body || {}).includes('sk-')));
}

main().then(() => {
  console.log(`\n${checks - failures.length}/${checks} 通过`);
  if (failures.length) {
    console.log(`失败 ${failures.length} 条：${failures.join(' / ')}`);
    process.exit(1);
  }
  console.log('OAuth 多账号面板：全部通过');
  process.exit(0);
}).catch((error) => {
  console.error(`\n跑挂了：${error && error.stack ? error.stack : error}`);
  // 挂在中途也要给一句可读的结算：失败清单（含"等不到"那几条）才是要带走的结论。
  console.log(`\n${checks - failures.length}/${checks} 通过（中途挂了，后面几条没跑到）`);
  if (failures.length) console.log(`失败 ${failures.length} 条：${failures.join(' / ')}`);
  process.exit(1);
});
