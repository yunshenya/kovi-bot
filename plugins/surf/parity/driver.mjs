// SPDX-License-Identifier: GPL-3.0-only
// Parity driver: runs every case in tests/fixtures/cases.json through the REAL
// surfcore functions (baseline 59ec306) and writes tests/fixtures/expected.json.
//
//   SURFCORE_DIR=/path/to/surfcore node parity/driver.mjs
//
// Virtual clock: Date.now() is pinned to case.now. Fixed RNG: Math.random()
// replays case.rng (throws when the sequence is exhausted, so hidden random
// draws cannot slip through). TZ is pinned to Asia/Shanghai.
process.env.TZ = 'Asia/Shanghai';
import fs from 'node:fs';
import path from 'node:path';
import { execSync } from 'node:child_process';
import { fileURLToPath, pathToFileURL } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const FIX = path.join(HERE, '..', 'tests', 'fixtures');
const SURF = path.resolve(process.env.SURFCORE_DIR || path.join(HERE, '..', '..', '..', '..', 'surfcore'));
const src = (f) => pathToFileURL(path.join(SURF, 'src', f)).href;

const head = execSync('git rev-parse --short HEAD', { cwd: SURF }).toString().trim();
const table = JSON.parse(fs.readFileSync(path.join(FIX, 'cases.json'), 'utf8'));
if (!head.startsWith(table.surfcoreCommit)) throw new Error(`surfcore HEAD ${head} != baseline ${table.surfcoreCommit}`);

const wakePolicy = await import(src('wake-policy.js'));
const groupPolicy = await import(src('group-policy.js'));
const v2wait = await import(src('v2-wait.js'));
const sensitive = await import(src('sensitive.js'));
const tokenGuard = await import(src('token-guard.js'));
const turnGuard = await import(src('turn-guard.js'));
const fish = await import(src('fish-guard.js'));
const closure = await import(src('conversation-closure.js'));
const snapshot = await import(src('context-snapshot.js'));
const modelView = await import(src('qq-model-view.js'));
const md = await import(src('md-to-plain.js'));
const persona = await import(src('persona-layers.js'));
const roleCard = await import(src('role-card.js'));
const budget = await import(src('token-budget.js'));

// ── bridge.js internals are closures inside main(); extract their source verbatim.
const BRIDGE = fs.readFileSync(path.join(SURF, 'src', 'bridge.js'), 'utf8');
function block(startNeedle) {
  const start = BRIDGE.indexOf(startNeedle);
  if (start < 0) throw new Error(`not found in bridge.js: ${startNeedle}`);
  let i = BRIDGE.indexOf('{', start + startNeedle.length - 1);
  // skip the parameter list for functions
  if (startNeedle.startsWith('function')) i = BRIDGE.indexOf('{', BRIDGE.indexOf(')', start));
  let depth = 0;
  for (let j = i; j < BRIDGE.length; j += 1) {
    const c = BRIDGE[j];
    if (c === '{') depth += 1;
    else if (c === '}') { depth -= 1; if (depth === 0) return BRIDGE.slice(start, j + 1); }
  }
  throw new Error(`unbalanced: ${startNeedle}`);
}
function between(a, b) {
  const s = BRIDGE.indexOf(a);
  const e = BRIDGE.indexOf(b, s);
  if (s < 0 || e < 0) throw new Error(`anchor not found: ${a} / ${b}`);
  return BRIDGE.slice(s, e);
}
const lineOf = (needle) => BRIDGE.slice(0, BRIDGE.indexOf(needle)).split('\n').length;
const RAND_INT = between('const randInt = (min, max) => {', '  let selfNickname');
const bridgeFns = new Function('cfg', 'groupProfile', 'selfNicknameIn', `
  let selfNickname = selfNicknameIn;
  ${RAND_INT}
  ${block('const WAKE_PRIORITY = {')}
  ${block('function wakePriorityV2(reason)')}
  ${block('function clampGapV2(ms, sendCfg)')}
  ${block('function computeGapsV2(messages, gapMode, gapMs, gaps, sendCfg)')}
  ${block('function singleLineForQQ(s)')}
  ${block('function splitLongSegment(segment, max)')}
  ${block('function isDirectedAtAi(textContent)')}
  ${block('function isDirectAddress(textContent, event, kind)')}
  ${block('function evaluateWakeTriggerV2(key, st, event, kind, textContent, plainContent, quoteTargetIsSelf)')}
  return { wakePriorityV2, computeGapsV2, singleLineForQQ, splitLongSegment, isDirectedAtAi, isDirectAddress, evaluateWakeTriggerV2 };
`);
// M18 rate-limit block of sendWakePromptV2 (verbatim slice), wrapped so the
// early `return;` means "deferred" and setTimeout captures the retry delay.
const RATE = between('    const now = Date.now();\n    const maxPerMinute = Number(cfg.socialV2?.wake?.maxWakePerMinute)', '    // Only a real new wake resets observation');
const rateGate = new Function('st', 'cfg', 'directWake', 'tokenGuardCfg', 'setTimeout', 'log', 'isTimerWakeReason', 'sendWakePromptV2', 'key', 'reason', `${RATE}\n return 'pass';`);
const BATCH = between('const batchMs = Math.max(1000', '\n');
const batchFn = new Function('st', `${BATCH}; return batchMs;`);
const sources = {
  'bridge.js:randInt': lineOf('const randInt = (min, max) => {'),
  'bridge.js:WAKE_PRIORITY': lineOf('const WAKE_PRIORITY = {'),
  'bridge.js:computeGapsV2': lineOf('function computeGapsV2('),
  'bridge.js:splitLongSegment': lineOf('function splitLongSegment('),
  'bridge.js:isDirectedAtAi': lineOf('function isDirectedAtAi('),
  'bridge.js:evaluateWakeTriggerV2': lineOf('function evaluateWakeTriggerV2('),
  'bridge.js:rateLimit': lineOf('    const maxPerMinute = Number(cfg.socialV2?.wake?.maxWakePerMinute)'),
  'bridge.js:batchMs': lineOf('const batchMs = Math.max(1000'),
};

// ── virtual clock + fixed RNG
const realNow = Date.now;
let rngSeq = [];
Math.random = () => {
  if (!rngSeq.length) throw new Error('RNG sequence exhausted');
  return rngSeq.shift();
};

const turnScript = ({ options, ops }) => {
  const g = turnGuard.createTurnGuard(options);
  const out = [{ config: g.config }];
  for (const [op, sid, a, b] of ops) {
    let r;
    if (op === 'begin') { const s = g.begin(sid, 'k', table.now); r = { steps: s.steps, stopped: s.stopped }; }
    else if (op === 'step') r = g.noteStep(sid);
    else if (op === 'error') r = g.noteToolError(sid, a, b);
    else if (op === 'budget') r = g.noteBudgetExhausted(sid, a);
    else if (op === 'end') r = g.end(sid);
    const s = g.get(sid);
    out.push({ op, result: r ?? null, steps: s ? s.steps : null, stopped: s ? s.stopped : null });
  }
  return out;
};

const assess = (input) => (input == null ? null : closure.assessConversationClosure(input));
const H = {
  isHardDirectWakeReason: (a) => wakePolicy.isHardDirectWakeReason(a.reason),
  hasStrictDirectUnread: (a) => wakePolicy.hasStrictDirectUnread(a.unread, a.opts),
  normalizeGroupPolicy: (a) => groupPolicy.normalizeGroupPolicy(a.raw ?? undefined),
  groupTier: (a) => groupPolicy.groupTier(a),
  shouldSkipTriggerForTier: (a) => groupPolicy.shouldSkipTriggerForTier(a.reason, a.tier),
  looksLikeUnfinished: (a) => v2wait.looksLikeUnfinished(a.text),
  sensitiveTest: (a) => sensitive.SENSITIVE_RE.test(a.text),
  evaluateWakeBudget: (a, c) => tokenGuard.evaluateWakeBudget({ ...a, now: c.now }),
  evaluateOutbound: (a) => tokenGuard.evaluateOutbound(a),
  localDayStart: (a) => tokenGuard.localDayStart(a.now),
  msUntilNextLocalDay: (a) => tokenGuard.msUntilNextLocalDay(a.now),
  turnGuardScript: turnScript,
  isExpectedToolError: (a) => turnGuard.isExpectedToolError(a.text),
  normalizeQqFishGuard: (a) => fish.normalizeQqFishGuard(a.raw ?? undefined),
  isFishName: (a) => fish.isFishName(a.name, a.guard),
  isFishGroupName: (a) => fish.isFishGroupName(a.name, a.guard),
  assessFishDensity: (a, c) => fish.assessFishDensity(a.messages, { now: c.now, ...a.opts }),
  fishGuardReasonText: (a) => fish.fishGuardReasonText(a.assessment),
  fishGuardPromptLine: (a) => fish.fishGuardPromptLine(a.assessment, a.opts),
  appendFishGuardTrigger: (a, c) => fish.appendFishGuardTrigger(a.state, { now: c.now, ...a.opts }),
  normalizeClosureConfig: (a) => closure.normalizeClosureConfig(a.raw ?? undefined),
  classifyMessage: (a) => closure.classifyMessage(a.msg),
  assessConversationClosure: (a) => closure.assessConversationClosure(a.input),
  formatClosureRecord: (a, c) => closure.formatClosureRecord(a.record, c.now),
  closurePromptBlock: (a, c) => closure.closurePromptBlock(assess(a.input), { now: c.now, ...a.opts }),
  makeClosureRecord: (a, c) => closure.makeClosureRecord({ now: c.now, assessment: assess(a.input), ...a.opts }),
  normalizeClosureRecord: (a) => closure.normalizeClosureRecord(a.raw, a.config),
  closureSuppressesWake: (a, c) => closure.closureSuppressesWake(a.record, a.reason, c.now),
  reopenClosure: (a, c) => closure.reopenClosure(a.record, { now: c.now, ...a.opts }),
  closureStatus: (a, c) => closure.closureStatus(a.record, c.now),
  closeGate: (a) => closure.closeGate(assess(a.input), a.config),
  buildContextSnapshot: (a) => snapshot.buildContextSnapshot(a.opts),
  jsRadix36: (a) => a.value.toString(36),
  compactModelMessage: (a) => modelView.compactModelMessage(a.message),
  compactModelData: (a) => modelView.compactModelData(a.data),
  serializeModelData: (a) => modelView.serializeModelData(a.data),
  mdToPlain: (a) => md.mdToPlain(a.md),
  splitForQQ: (a) => md.splitForQQ(a.text, a.max ?? undefined),
  truncateText: (a) => md.truncateText(a.value, a.max ?? undefined),
  truncateTextTail: (a) => md.truncateTextTail(a.value, a.max ?? undefined),
  splitLongSegment: (a) => bridgeFns({}, null, '').splitLongSegment(a.segment, a.max ?? undefined),
  singleLineForQQ: (a) => bridgeFns({}, null, '').singleLineForQQ(a.text),
  computeGapsV2: (a) => bridgeFns({}, null, '').computeGapsV2(a.messages, a.gapMode, a.gapMs, a.gaps, a.sendCfg),
  wakePriorityV2: (a) => bridgeFns({}, null, '').wakePriorityV2(a.reason),
  isDirectedAtAi: (a) => bridgeFns({}, null, '').isDirectedAtAi(a.text),
  isDirectAddress: (a) => bridgeFns({ social: { mustReplyKeywords: a.mustReplyKeywords } }, null, a.selfNickname)
    .isDirectAddress(a.text, { self_id: a.selfId }, a.kind),
  evaluateWakeTriggerV2: (a) => bridgeFns({}, () => ({ large: a.large }), a.selfNickname)
    .evaluateWakeTriggerV2('group:1', { wakeConfig: { triggers: a.triggers } }, a.event, a.kind, a.plain, a.plain, a.quoteTargetIsSelf),
  rateLimitGateV2: (a) => {
    const st = { wakeTimes: a.wakeTimes };
    let waitMs = null;
    const cfg = { socialV2: { wake: { maxWakePerMinute: a.maxWakePerMinute, maxWakePerHour: a.maxWakePerHour } } };
    const tg = () => ({ ...tokenGuard.DEFAULT_TOKEN_GUARD, ...a.tokenGuard });
    const r = rateGate(st, cfg, a.directWake, tg, (fn, ms) => { waitMs = ms; return { unref() {} }; }, () => {}, () => false, () => {}, 'group:1', 'x');
    return r === 'pass' ? { deferred: false } : { deferred: true, retryInMs: waitMs };
  },
  batchWindowMs: (a) => batchFn({ wakeConfig: { batchWindowMs: a.batchWindowMs } }),
  personaSceneFromKey: (a) => persona.personaSceneFromKey(a.key ?? undefined, a.platform ?? undefined),
  composePersonaLayers: (a) => persona.composePersonaLayers(a.opts),
  parseRoleSections: (a) => roleCard.parseRoleSections(a.text),
  selectRoleText: (a) => roleCard.selectRoleText(a.text, a.mode),
  parseCnyText: (a) => budget.parseCnyText(a.input),
  parseTokenText: (a) => budget.parseTokenText(a.input),
  normalizeLimitPair: (a) => budget.normalizeLimitPair(a.input),
  normalizeLimits: (a) => budget.normalizeLimits(a.input),
  normalizeUsage: (a) => budget.normalizeUsage(a.input),
  collectHits: (a) => budget.collectHits(a.usage, a.limits, a.opts),
  evaluateBudget: (a) => budget.evaluateBudget(a.usage, a.limits, a.opts),
  collectAlerts: (a) => budget.collectAlerts(a.usage, a.limits),
  formatMoney: (a) => budget.formatMoney(a.value),
  formatTokens: (a) => budget.formatTokens(a.value),
  blockMessage: (a) => budget.blockMessage(budget.evaluateBudget(a.usage, budget.normalizeLimits(a.limits)).hits),
  localDayKey: (a) => budget.localDayKey(a.now),
};

for (const m of [await import('./p2-memory.mjs'), await import('./p2-purpose.mjs')]) Object.assign(H, await m.handlers({ src, SURF }));

const expected = {};
const counts = {};
for (const c of table.cases) {
  const h = H[c.fn];
  if (!h) throw new Error(`no handler for ${c.fn}`);
  Date.now = () => c.now;
  rngSeq = Array.isArray(c.rng) ? [...c.rng] : (Array.isArray(c.args?.rng) ? [...c.args.rng] : []);
  let out;
  try {
    const v = h(c.args, c);
    out = { ok: v === undefined ? null : v };
  } catch (e) {
    out = { error: String(e?.message ?? e) };
  }
  // round-trip through JSON so undefined/NaN follow JSON.stringify semantics
  expected[c.id] = JSON.parse(JSON.stringify(out));
  counts[c.fn] = (counts[c.fn] || 0) + 1;
}
Date.now = realNow;
fs.writeFileSync(path.join(FIX, 'expected.json'), JSON.stringify({ surfcoreCommit: head, sources, results: expected }, null, 1) + '\n');
console.log(`${table.cases.length} cases, ${Object.keys(counts).length} functions -> tests/fixtures/expected.json`);
