// SPDX-License-Identifier: GPL-3.0-only
// Generates the fixed, synthetic parity case table (tests/fixtures/cases.json).
// All names / ids / texts below are invented for testing; no real chat logs.
// Deterministic: no Date.now / Math.random here.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const OUT = path.join(HERE, '..', 'tests', 'fixtures', 'cases.json');

// 2026-10-26 15:33:20 UTC+8 — virtual clock base for every case.
const NOW = 1793000000000;
const MIN = 60_000;
const cases = [];
let n = 0;
const add = (fn, args, extra = {}) => cases.push({ id: `${String(++n).padStart(4, '0')}-${fn}`, fn, args, now: NOW, ...extra });

const msg = (seq, sender, text, ago, o = {}) => ({
  seq, messageId: String(-9000 - seq), sender, userId: String(10000 + (o.uid ?? seq)), text, plain: text, time: NOW - ago, ...o,
});

// ── texts reused across classifiers ─────────────────────────────────────────
const TEXTS = [
  '', '   ', '嗯', '嗯嗯', '好的~', '哈哈哈哈', 'ok', 'OK!', '收到', '谢谢', '晚安', '拜拜啦', '先这样吧，我去吃饭了',
  '今天天气怎么样？', '你吃了吗', '这个是什么', '帮我查一下明天的车票', '推荐一首歌', '我跟你讲', '然后', '等一下，',
  '说好了，就这么定', '这是一段很普通的陈述句，没有问题也没有请求。', '[图片]', '？', '??', '666', '睡了',
  '你是不是机器人', '芸汐在吗', '你是真人吗', 'AI 能不能写诗？', 'ds 是什么', 'DSL 好难', '怎么不说话', '你比他强',
  '模型今天好慢吧', '这是 https://example.com/a/b?c=1 的链接，记得看', '代码在 C:\\Users\\demo\\x.txt 里',
  'password=hunter22', 'token: abcdef123', '/home/demo/secret', 'api_key 是 sk-test-1234', '普通句子 token 而已',
  '我的密码是 abc', 'authorization bearer xyz123', '\\\\server\\share\\f', '😀😀😀', '你知道', '对了', '其实吧',
  '回头说', 'hello world.', '结束了。', '今天好累啊…', '这句没说完，', '还有：',
];

// ── wake policy ─────────────────────────────────────────────────────────────
for (const r of ['atMention', 'nameMention', 'poke', 'private', 'admin', 'question', 'keyword:芸汐', 'atMention:x', 'probability', '', null, 'speaker:某人']) add('isHardDirectWakeReason', { reason: r });
add('hasStrictDirectUnread', { unread: [msg(1, '路人甲', '大家好', MIN)], opts: { selfNickname: '芸汐' } });
add('hasStrictDirectUnread', { unread: [msg(1, '路人甲', '@芸汐 在吗', MIN)], opts: { selfNickname: '芸汐' } });
add('hasStrictDirectUnread', { unread: [msg(1, '路人甲', '芸汐在吗', MIN)], opts: { selfNickname: '芸汐' } });
add('hasStrictDirectUnread', { unread: [msg(1, '主人', '在吗', MIN, { isOwner: true })], opts: { selfNickname: '芸汐', includeOwner: true } });
add('hasStrictDirectUnread', { unread: [msg(1, '主人', '在吗', MIN, { isOwner: true })], opts: { selfNickname: '芸汐' } });
add('hasStrictDirectUnread', { unread: [msg(1, '路人甲', '嗯', MIN, { quoteTargetIsSelf: true })], opts: {} });
add('hasStrictDirectUnread', { unread: [msg(1, '我', '@芸汐', MIN, { isSelf: true })], opts: { selfNickname: '芸汐' } });
add('hasStrictDirectUnread', { unread: [{ seq: 2, text: '@YunXi hi' }], opts: { selfNickname: 'yunxi' } });
add('hasStrictDirectUnread', { unread: null, opts: {} });

// ── group policy ────────────────────────────────────────────────────────────
for (const raw of [{}, null, { enabled: false }, { largeThreshold: 5, activeWindowMs: 1, activeMessageThreshold: 99999 }, { largeThreshold: '300', overrides: { 'group:123': 'large', 'group:abc': 'small', 'private:1': 'small', 'group:456': 'weird' } }, { largeThreshold: 'x', activeMessageThreshold: 12.6 }]) add('normalizeGroupPolicy', { raw });
for (const o of [
  { key: 'group:1', memberCount: 10, activityCount: 5 },
  { key: 'group:1', memberCount: 200, activityCount: 0 },
  { key: 'group:1', memberCount: 199, activityCount: 60 },
  { key: 'group:1', memberCount: 199, activityCount: 59 },
  { key: 'group:123', memberCount: 1, activityCount: 0, policy: { overrides: { 'group:123': 'large' } } },
  { key: 'group:123', memberCount: 900, activityCount: 0, policy: { overrides: { 'group:123': 'small' } } },
  { key: 'group:9', memberCount: 900, activityCount: 900, policy: { enabled: false } },
]) add('groupTier', o);
for (const r of ['question', 'keyword:芸汐', 'probability', 'anyMessage', 'atMention', 'nameMention', 'replyCheck']) for (const t of ['large', 'small']) add('shouldSkipTriggerForTier', { reason: r, tier: t });

// ── v2-wait / sensitive ─────────────────────────────────────────────────────
for (const t of TEXTS) add('looksLikeUnfinished', { text: t });
for (const t of TEXTS) add('sensitiveTest', { text: t });

// ── token guard ─────────────────────────────────────────────────────────────
const dayStart = NOW - (15 * 60 + 33) * MIN - 20_000; // 2026-10-26 00:00 UTC+8
const wakes = (k) => Array.from({ length: k }, (_, i) => dayStart + (i + 1) * 10 * MIN);
for (const o of [
  { key: 'group:1', wakeTimes: [] },
  { key: 'group:1', wakeTimes: wakes(20) },
  { key: 'group:1', wakeTimes: wakes(20), direct: true },
  { key: 'group:1', wakeTimes: wakes(20), direct: true, guard: { directBypassDay: false } },
  { key: 'private:2', wakeTimes: wakes(10) },
  { key: 'private:2', wakeTimes: wakes(9) },
  { key: 'group:1', wakeTimes: [NOW - 30_000] },
  { key: 'group:1', wakeTimes: [NOW - 30_000], direct: true },
  { key: 'group:1', wakeTimes: [NOW - 30_000], direct: true, guard: { directBypassGap: false } },
  { key: 'group:1', wakeTimes: [NOW - 130_000], cost: 8 },
  { key: 'group:1', wakeTimes: [NOW - 130_000], cost: 7.999 },
  { key: 'group:1', wakeTimes: [NOW - 130_000], cost: 12.345, guard: { maxDailyCostCNY: 10.5 } },
  { key: 'group:1', wakeTimes: wakes(30), guard: { enabled: false } },
  { key: 'group:1', wakeTimes: ['x', -1, 0, NOW - 1000, String(NOW - 2000)] },
  { key: 'group:1', wakeTimes: [dayStart - 1000, dayStart - 2000], guard: { maxWakesPerDay: 1 } },
  { key: 'group:1', wakeTimes: [], guard: { maxWakesPerDay: 0, minWakeGapMs: 0 } },
]) add('evaluateWakeBudget', o);
for (const o of [{}, { used: 7, count: 1 }, { used: 8, count: 1 }, { used: 3, count: 6 }, { used: 0, count: 0 }, { used: 2.6, count: 2.4 }, { used: 100, count: 1, guard: { enabled: false } }, { used: 1, count: 1, guard: { maxOutboundPerTurn: 0 } }, { used: 1, count: 1, guard: { maxOutboundPerTurn: 1.6 } }]) add('evaluateOutbound', o);
for (const t of [NOW, dayStart, dayStart - 1, dayStart + 86_400_000 - 1, 1798732800000 /* 2027-01-01 */]) { add('localDayStart', { now: t }); add('msUntilNextLocalDay', { now: t }); }

// ── turn guard (scripted) ───────────────────────────────────────────────────
add('turnGuardScript', { options: {}, ops: [['begin', 's1'], ...Array.from({ length: 41 }, () => ['step', 's1']), ['step', 's1']] });
add('turnGuardScript', { options: { maxSteps: 3, maxRepeatedErrors: 2 }, ops: [['begin', 's1'], ['error', 's1', 'qq_x', 'timeout after 300 ms'], ['error', 's1', 'qq_x', 'timeout  after 5000 ms'], ['step', 's1']] });
add('turnGuardScript', { options: {}, ops: [['begin', 's1'], ['error', 's1', 'qq_close_conversation', '收尾失败：请先回答'], ['error', 's1', 'qq_close_conversation', '收尾失败：请先回答'], ['error', 's1', 'qq_close_conversation', '收尾失败：请先回答'], ['error', 's1', 'qq_y', 'ECONNRESET 1'], ['error', 's1', 'qq_z', 'ECONNRESET 1'], ['error', 's1', 'qq_y', 'ECONNRESET 2'], ['error', 's1', 'qq_y', 'ECONNRESET 3.5']] });
add('turnGuardScript', { options: { maxSteps: 'x', maxRepeatedErrors: 0 }, ops: [['step', 'none'], ['begin', 'a'], ['budget', 'a', [{ scope: 'qq' }]], ['step', 'a'], ['budget', 'a', []], ['end', 'a'], ['step', 'a'], ['begin', 'b'], ['error', 'b', null, null], ['error', 'b', null, undefined]] });
add('turnGuardScript', { options: { maxRepeatedErrors: 1 }, ops: [['begin', 'c'], ['error', 'c', 't', 'Permission denied'], ['error', 'c', 't', '  some   err  x'.repeat(30)]] });
for (const t of ['收尾失败', 'not allowed here', 'Invalid token', 'socket hang up', '', null, '参数错误', 'Network timeout']) add('isExpectedToolError', { text: t });

// ── fish guard ──────────────────────────────────────────────────────────────
for (const raw of [{}, null, { windowMs: 1000, maxFish: 99, maxFishRatio: 2, fishIds: ['12345', 'abc', '1'], namePrefixes: '鲸, 鲨；', exemptIds: [10001], groupNestIds: ['987654'] }, { enabled: 'yes', bypassDirectAddress: false, nameSuffixes: [], cooldownMs: 5 }, { windowMs: 30 * MIN }]) add('normalizeQqFishGuard', { raw });
for (const name of ['咸鱼', '摸鱼2', '大肥鱼研究员', 'SuperFish_', 'fish✨', '鲸鱼🐳', '普通人', '', '肥 鱼', 'FISH', '鱼丸粗面', '０１鱼１２', '\u200b咸鱼\u200b']) add('isFishName', { name, guard: {} });
add('isFishName', { name: '咸鱼', guard: { exemptNames: ['咸鱼'] } });
add('isFishName', { name: '鲨鲨', guard: { namePrefixes: ['鲨'] } });
for (const name of ['摸鱼后援会', '肥鱼窝', 'fish club', '读书会', '']) add('isFishGroupName', { name, guard: {} });
const fishMsgs = (names, start = 1) => names.map((s, i) => msg(start + i, s, '水一条', (names.length - i) * 20_000, { uid: 100 + (s.length * 7 + s.charCodeAt(0)) % 50 }));
const densityCases = [
  [fishMsgs(['咸鱼', '摸鱼', '鱿鱼', '肥鱼a', '小fish', '人类'])],
  [fishMsgs(['咸鱼', '咸鱼', '咸鱼', '咸鱼', '咸鱼'])],
  [fishMsgs(['咸鱼', '摸鱼', '咸鱼', '摸鱼', '咸鱼'])],
  [fishMsgs(['咸鱼', '摸鱼', '人', '咸鱼', '摸鱼', '人', '咸鱼', '摸鱼', '咸鱼', '摸鱼', '咸鱼', '人', '咸鱼'])],
  [fishMsgs(['咸鱼', '摸鱼', '人']), { groupName: '摸鱼后援会' }],
  [fishMsgs(['咸鱼', '摸鱼', '鱿鱼']), { groupId: '987654', guard: { groupNestIds: ['987654'] } }],
  [[...fishMsgs(['咸鱼', '摸鱼', '鱿鱼', '肥鱼a', '小fish']), msg(50, '我', 'hi', 1000, { isSelf: true })]],
  [[msg(1, '咸鱼', 'a', 11 * MIN), msg(2, '摸鱼', 'b', 12 * MIN), msg(3, '鱿鱼', 'c', 13 * MIN), msg(4, '金鱼', 'd', 14 * MIN), msg(5, '甲鱼', 'e', 15 * MIN)]],
  [[msg(1, '人', 'a', MIN, { fish: true }), msg(2, '人2', 'b', MIN, { userId: '55555' }), msg(3, '主人鱼', 'c', MIN, { isOwner: true }), msg(4, '戳', '', MIN, { kind: 'poke' })], { guard: { fishIds: ['55555'] } }],
  [fishMsgs(['咸鱼', '摸鱼']), { guard: { enabled: false } }],
  [null],
];
for (const [messages, opts = {}] of densityCases) add('assessFishDensity', { messages, opts });
for (const a of [null, { blocked: false }, { reason: 'cooldown', until: NOW + 125_000 }, { until: NOW + 30_000 }, { blocked: true, reason: 'fish-count', windowMs: 600000, fishCount: 5, effectiveMaxFish: 3, groupIsFishNest: true }, { blocked: true, reason: 'fish-streak', consecutiveFish: 6, consecutiveFishSenders: 2 }, { blocked: true, reason: 'fish-streak-single', consecutiveFish: 5 }, { blocked: true, reason: 'fish-ratio', fishMessages: 9, totalMessages: 13, fishRatio: 9 / 13 }]) {
  add('fishGuardReasonText', { assessment: a });
  add('fishGuardPromptLine', { assessment: a, opts: {} });
  add('fishGuardPromptLine', { assessment: a ? { ...a, rawBlocked: true } : a, opts: { bypass: true } });
}
add('appendFishGuardTrigger', { state: {}, opts: { key: 'group:42', groupName: '测试群', until: NOW + 600000, assessment: { reason: 'fish-count', fishCount: 5, fishMessages: 6, totalMessages: 7, fishRatio: 6 / 7, consecutiveFish: 2 } } });
add('appendFishGuardTrigger', { state: { fishGuardLog: Array.from({ length: 30 }, (_, i) => ({ at: i })) }, opts: { key: 'private:1', assessment: {} } });

// ── conversation closure ────────────────────────────────────────────────────
for (const raw of [{}, null, [], { cooldownMs: 1, maxSummaryChars: 9999, maxNextOpeningChars: '50', enabled: 0, promptInWake: false }]) add('normalizeClosureConfig', { raw });
for (const t of TEXTS) add('classifyMessage', { msg: t });
add('classifyMessage', { msg: { plain: '', media: [{ type: 'image' }] } });
add('classifyMessage', { msg: { text: '好的', atSelf: true, quoteSelf: 1 } });
add('classifyMessage', { msg: { tail: '说好了' } });
add('classifyMessage', { msg: null });
const self = (seq, text, ago) => msg(seq, '芸汐', text, ago, { isSelf: true, uid: 1 });
const conv = [
  { kind: 'group', messages: [] },
  { kind: 'private', messages: [msg(1, '甲', '你吃了吗', 2 * MIN)] },
  { kind: 'private', messages: [msg(1, '甲', '在干嘛', 5 * MIN), self(2, '在看书', 4 * MIN), msg(3, '甲', '嗯嗯', 3 * MIN)] },
  { kind: 'group', messages: [msg(1, '甲', '今天好热', 50 * MIN), self(2, '是啊', 40 * MIN), msg(3, '乙', '哈哈', 35 * MIN)] },
  { kind: 'group', messages: [msg(1, '甲', '晚安', 1 * MIN), self(2, '晚安~', 30_000)] },
  { kind: 'group', messages: [msg(1, '甲', '帮我查一下天气', 1 * MIN)], unread: [msg(1, '甲', '帮我查一下天气', 1 * MIN)] },
  { kind: 'private', messages: [msg(1, '甲', '好', 2 * MIN), self(2, '那我先去忙？', 1 * MIN)], pendingThoughts: [{ text: '想问他周末', expiresAt: NOW + MIN }, { text: '过期', expiresAt: NOW - 1 }], activeTopics: [{ text: '周末', pendingQuestion: '去哪' }, { text: '' }] },
  { kind: 'group', messages: Array.from({ length: 14 }, (_, i) => (i % 2 ? self(i + 1, '嗯', (14 - i) * 30_000) : msg(i + 1, '甲', '哦', (14 - i) * 30_000))) },
  { kind: 'group', messages: [msg(1, '甲', '说好了，就这么定', 2 * MIN), self(2, '好', MIN)] },
  { kind: 'private', messages: [msg(1, '甲', '这是一段很普通的陈述句，没有问题也没有请求。', 2 * MIN, { atSelf: true })] },
  { kind: 'group', messages: [self(1, '你们在聊什么？', 3 * MIN)] },
  { kind: 'group', messages: [msg(1, '甲', '[图片]', MIN), msg(2, '乙', '', MIN, { kind: 'poke' })] },
];
for (const c of conv) add('assessConversationClosure', { input: { key: 'group:7', now: NOW, ...c } });
const rec = { at: NOW - 25 * MIN, reason: 'topic-done', summary: '聊完了周末计划', nextOpening: '问问去没去成', cooldownUntil: NOW - 5 * MIN };
for (const r of [null, {}, rec, { ...rec, reason: 'weird', summary: '', nextOpening: '' }, { at: NOW - 30_000, reason: 'busy' }, { at: NOW - 3 * 3600_000, reason: 'explicit-end' }]) add('formatClosureRecord', { record: r });
for (const c of conv.slice(0, 6)) for (const r of [null, rec, { ...rec, reopenedAt: NOW - 2 * MIN }, { ...rec, reopenedAt: NOW - 20 * MIN }]) add('closurePromptBlock', { input: { key: 'group:7', now: NOW, ...c }, opts: { record: r } });
add('closurePromptBlock', { input: { kind: 'group', now: NOW, messages: [msg(1, '甲', '你好', MIN)] }, opts: { config: { promptInWake: false } } });
add('makeClosureRecord', { input: { kind: 'group', now: NOW, messages: [msg(1, '甲', '晚安', MIN)] }, opts: { key: 'group:7', kind: 'group', body: { summary: '长'.repeat(200), nextOpening: '下次问问' } } });
add('makeClosureRecord', { input: { kind: 'private', now: NOW, messages: [msg(1, '甲', '好的', MIN)] }, opts: { key: 'private:3', kind: 'private', body: { reason: 'busy' }, config: { cooldownMs: 120000, maxSummaryChars: 20 } } });
add('makeClosureRecord', { input: null, opts: { key: 5, body: { reason: 'nope', summary: '😀'.repeat(170) } } });
for (const r of [null, [], { at: 0 }, { at: 'x' }, { at: NOW, reason: 'tired', summary: 's', cooldownUntil: 0, reopenedAt: -3, lastOtherKind: 3, reopenReason: '原因'.repeat(30), turns: '4' }, { at: NOW + 0.4, kind: 'private', lastSelfKind: 'ack' }]) add('normalizeClosureRecord', { raw: r, config: {} });
for (const reason of ['probability', 'replyCheck', 'proactiveCheck:x', 'atMention', 'private', '']) for (const r of [null, { cooldownUntil: NOW + 1 }, { cooldownUntil: NOW }, { cooldownUntil: 0 }]) add('closureSuppressesWake', { record: r, reason });
for (const r of [null, { ...rec }, { ...rec, reopenedAt: NOW - 30_000 }, { ...rec, reopenedAt: NOW - 90_000 }]) add('reopenClosure', { record: r, opts: { reason: '新消息'.repeat(20) } });
add('closeGate', { input: null, config: { enabled: false } });
add('closeGate', { input: null, config: {} });
for (const c of conv.slice(4, 8)) add('closeGate', { input: { now: NOW, ...c }, config: {} });
add('closeGate', { input: { now: NOW, ...conv[5] }, config: { requireNoOpenQuestion: false } });

// ── context snapshot (fixed RNG) ────────────────────────────────────────────
const st = {
  unread: [msg(5, '甲', '第一条未读', 3 * MIN), msg(6, '乙', '长'.repeat(250), 2 * MIN, { quoteTargetIsSelf: true }), self(7, '我自己', MIN), msg(8, '甲', '  有   空格  ', 30_000, { media: [{ type: 'image' }] })],
  recentMessages: [msg(1, '甲', 'a', 9 * MIN), msg(2, '乙', 'b', 8 * MIN), msg(3, '甲', 'c', 7 * MIN), self(4, 'd', 6 * MIN), msg(5, '丙', 'e'.repeat(300), 5 * MIN, { hasMedia: true }), { seq: 9, user_id: 777, text: 'x', at: NOW - 1 }],
  lastWakeReason: 'atMention', lastAiReplyAt: NOW - MIN, closure: { at: NOW - 3 * MIN, reason: 'natural', summary: 'S'.repeat(220), nextOpening: 'N'.repeat(130) },
  wakeConfig: { mode: 'diving', infinite: false, sleepUntil: NOW + 3600_000, triggers: { atMention: true } },
};
add('buildContextSnapshot', { opts: { key: 'group:7', st, now: NOW }, rng: [0.123456789] });
add('buildContextSnapshot', { opts: { key: 'group:7', st, now: NOW, caps: { unread: 1, recent: 2, activeMembers: 1, textChars: 10 }, afterSeq: 5, include: ['unread', 'social', 'bogus'] }, rng: [0.987654321] });
add('buildContextSnapshot', { opts: { key: 'private:1', st: {}, now: NOW, include: [] }, rng: [0.5] });
add('buildContextSnapshot', { opts: { key: 'private:1', st: { unread: [null, msg(1, '甲', 'x', 1)], recentMessages: [null] }, now: NOW, caps: { textChars: 5000, unread: 0 } }, rng: [0.000001] });
for (const r of [0, 0.1, 0.25, 0.3333333333333333, 0.7071067811865476, 0.9999999999999999, 1e-10, 0.4242]) add('jsRadix36', { value: r });

// ── qq-model-view ───────────────────────────────────────────────────────────
const mv = [
  { seq: 21, messageId: '-2026', sender: '小明', userId: '10001', text: '笑死', plain: '笑死', tail: '笑死', quoteTargetIsSelf: false, isOwner: false, ownerLabel: '', isSelf: false, media: [], hasMedia: false, forwardIds: [], hasForward: false, time: 0 },
  { seq: 22, text: '好', plain: '好 ', tail: ' 好', quote: { sender: '我', text: '等' }, quoteTargetIsSelf: true },
  { seq: 3, media: [{ type: 'image', file: 'f.jpg', url: 'http://x/f.jpg' }, { type: 'face', faceId: '' }, 'raw', { type: 'image', index: 7, file: '', url: '' }] },
  { seq: 0, messageId: 'm', media: [{ type: 'image', file: 'u', url: 'u' }, { type: 'image', file: 'a', url: 'b', faceId: 12 }] },
  { seq: 1.5, media: [{ file: null, url: undefined }] },
  { text: '', plain: null, nestedForwardIds: [], kind: '', isSelf: true },
];
for (const m of mv) add('compactModelMessage', { message: m });
add('compactModelMessage', { message: [1, 2] });
add('compactModelMessage', { message: 'str' });
add('compactModelData', { data: { ok: true, messages: mv.slice(0, 2), nested: { newMessages: [mv[2]], other: [{ messages: 'not-array' }] } } });
add('compactModelData', { data: [{ messages: [mv[3]] }, 5, null] });
add('serializeModelData', { data: { messages: [mv[0]], n: 1.5, s: '中文' } });

// ── md-to-plain / split ─────────────────────────────────────────────────────
const MD = [
  '# 标题\n\n**粗体** 和 *斜体* 以及 `代码`', '```js\nconst a = 1;\n\n```\n后面', '[链接](https://example.com) ![图](http://i/x.png) ![](http://i/y.png)',
  '- 列表一\n* 列表二\n+ 列表三\n1. 第一\n  12.   第二', '> 引用\n>不带空格', '| a | b |\n|---|---|\n| 1 | 2 |', '2 * 3 * 4 = 24', '***三星*** ~~删~~ __下划__',
  '一\n\n\n\n二', '  前后空白  ', '* 不是斜体*', '*斜体跨\n行*', '', '正常文本没有任何标记',
];
for (const t of MD) add('mdToPlain', { md: t });
const LONG = '第一行内容\n' + '甲'.repeat(30) + '\n' + '😀'.repeat(12) + '\n尾巴';
for (const [t, m] of [[LONG, 10], [LONG, 1], [LONG, 40], ['😀😀😀', 1], ['abc', 0], ['abc\ndef', 4], ['\nabcdef', 3], ['短', 4000], [LONG, NaN]]) { add('splitForQQ', { text: t, max: m }); add('truncateText', { value: t, max: m }); add('truncateTextTail', { value: t, max: m }); }
for (const [t, m] of [['你好，世界；这是一段，很长的、需要拆分的文本：看看效果,ok;yes', 8], ['链接 https://example.com/very/long/path?query=1 后面，还有内容', 10], ['😀'.repeat(20), 5], ['a'.repeat(25), 7], ['', 5], ['  短句  ', 500], ['甲，乙', 1], ['x'.repeat(10) + 'https://a.b/c' + 'y'.repeat(10), 4], ['A，B，C，D', NaN]]) add('splitLongSegment', { segment: t, max: m });
for (const t of ['  a \n  b\n\nc  ', 'x\t\ty', '', null]) add('singleLineForQQ', { text: t });

// computeGapsV2 with fixed RNG
const sendCfg = { burstIntervalMinMs: 1000, burstIntervalMaxMs: 3000, longGapProbability: 0.2, longGapMinMs: 5000, longGapMaxMs: 10000, maxGapMs: 10000, gapBaseMs: 800, gapPerCharMs: 20 };
const three = ['第一条', '第二条稍微长一点点', '三'];
add('computeGapsV2', { messages: three, gapMode: 'auto', sendCfg }, { rng: [0.5, 0.42, 0.1, 0.99] });
add('computeGapsV2', { messages: three, gapMode: 'auto', sendCfg }, { rng: [0.05, 0.3, 0.7, 0.0] });
add('computeGapsV2', { messages: three, gapMode: 'weird', sendCfg: { ...sendCfg, longGapProbability: 0 } }, { rng: [0.999, 0.001] });
add('computeGapsV2', { messages: three, gapMode: 'byLength', sendCfg });
add('computeGapsV2', { messages: ['x'.repeat(1000), 'y'], gapMode: 'byLength', sendCfg });
add('computeGapsV2', { messages: three, gapMode: 'fixed', gapMs: 2500, sendCfg });
add('computeGapsV2', { messages: three, gapMode: 'fixed', gaps: [50, 99999], sendCfg });
add('computeGapsV2', { messages: three, gapMode: 'fixed', gaps: [1], sendCfg: {} });
add('computeGapsV2', { messages: ['only'], gapMode: 'auto', sendCfg });
add('computeGapsV2', { messages: three, gapMode: 'auto', sendCfg: { burstIntervalMinMs: 3000, burstIntervalMaxMs: 1000, maxGapMs: 50 } }, { rng: [0.5, 0.5] });

// wake priority + trigger classification + directed-at-AI
for (const r of ['private', 'atMention', 'question', 'speaker:甲', 'nameMention', 'keyword:芸汐', 'anyMessage', 'replyCheck', 'timeout', 'history', 'backlog', 'proactiveCheck', 'probability', 'bootstrap', '', null]) add('wakePriorityV2', { reason: r });
for (const t of TEXTS) add('isDirectedAtAi', { text: t });
for (const t of ['@123456 你好', '芸汐呢', '叫芸汐', 'deepseek 牛', '普通话', '你行不行']) {
  add('isDirectAddress', { text: t, kind: 'group', selfId: '123456', selfNickname: '芸汐', mustReplyKeywords: ['deepseek', '在吗'] });
  add('isDirectAddress', { text: t, kind: 'private', selfId: '123456', selfNickname: '芸汐', mustReplyKeywords: [] });
}
const ev = (text, o = {}) => ({ self_id: 123456, user_id: 20002, sender: { card: '', nickname: '路人乙' }, message: [{ type: 'text', data: { text } }], ...o });
const allTr = { atMention: true, nameMention: true, keywords: ['DS', 'R1', '芸汐酱', ''], question: true, speakerIds: [20002], probability: 0.05 };
const trig = [
  ['private', {}, '随便', false, []],
  ['group', { anyMessage: true }, '随便', false, []],
  ['group', { anyMessage: true, atMention: true }, '随便', true, [0.9]],
  ['group', allTr, '你好', false, [], ev('', { message: [{ type: 'at', data: { qq: '123456' } }] })],
  ['group', allTr, '你好', false, [], undefined, true],
  ['group', allTr, '芸汐你好', false, []],
  ['group', allTr, 'ds 牛', false, []],
  ['group', allTr, 'ADS 牛', false, [0.9]],
  ['group', allTr, '芸汐酱来了', false, [], undefined, false, ''],
  ['group', allTr, '你是不是机器人', false, [], undefined, false, ''],
  ['group', allTr, '无关', false, [0.01], ev('无关', { user_id: 1 }), false, ''],
  ['group', { ...allTr, speakerIds: [] }, '无关', false, [0.01], undefined, false, ''],
  ['group', { ...allTr, speakerIds: [] }, '无关', false, [0.06], undefined, false, ''],
  ['group', { ...allTr, speakerIds: [] }, '无关', false, [0.01], undefined, true, ''],
  ['group', { ...allTr, speakerIds: [] }, 'R1 好用吗', false, [0.5], undefined, true, ''],
];
for (const [kind, triggers, plain, quoteSelf, rng, event, large = false, nick = '芸汐'] of trig) add('evaluateWakeTriggerV2', { kind, triggers, plain, quoteTargetIsSelf: quoteSelf, event: event ?? ev(plain), large, selfNickname: nick }, { rng });

// M18 rate-limit gate (maxWakePerMinute / maxWakePerHour)
for (const [times, direct, perMin, perHour, guard] of [
  [[], false, 1, 12, {}],
  [[NOW - 30_000], false, 1, 12, {}],
  [[NOW - 30_000], true, 1, 12, {}],
  [[NOW - 30_000], true, 1, 12, { directBypassGap: false }],
  [[NOW - 30_000], true, 1, 12, { enabled: false }],
  [Array.from({ length: 12 }, (_, i) => NOW - (i + 2) * 4 * MIN), false, 1, 12, {}],
  [Array.from({ length: 12 }, (_, i) => NOW - 59 * MIN + i * 1000), false, 1, 12, {}],
  [[NOW - 70_000], false, 1, 12, {}],
  [[NOW - 59_000, NOW - 1000], false, 0, 0, {}],
  [[NOW - 59_000, NOW - 1000], false, 2, 0, {}],
]) add('rateLimitGateV2', { wakeTimes: times, directWake: direct, maxWakePerMinute: perMin, maxWakePerHour: perHour, tokenGuard: guard });

// batch window (scheduleWakeV2)
for (const v of [undefined, 0, 500, 8000, 20000, '3000', 'x']) add('batchWindowMs', { batchWindowMs: v });

// ── persona layers / role card ──────────────────────────────────────────────
for (const [k, p] of [['group:1', ''], ['private:2', ''], ['', 'bili'], ['', 'pet'], ['x', 'qq'], [null, null]]) add('personaSceneFromKey', { key: k, platform: p });
const CORE = '# 你是谁\n你是测试角色。\n## 说话 〔二代〕\n用工具发言。\n## 分条 [v1]\n用空格分条。\n## 通用\n温柔一点。';
for (const o of [
  { core: CORE },
  { core: CORE, mode: 'v1' },
  { core: CORE, maxChars: 0 },
  { core: CORE, scene: '群聊短一点', daily: '今天有点困', tone: '', identity: '我是测试角色，主人是测试主人', sceneId: 'qq-group' },
  { core: CORE, scene: '群聊短一点', daily: '今天有点困', tone: '轻声细语', identity: '底座', personaMode: 'tone', sceneId: 'qq-private' },
  { core: CORE, scene: '场景'.repeat(40), daily: '日常'.repeat(40), identity: '底座', maxChars: 60, sceneId: 'bili' },
  { core: CORE, scene: 'S', daily: 'D', maxChars: 25 },
  { core: '只有核心', personaMode: 'tone' },
  { core: '', personaMode: 'tone' },
  {},
  { core: '😀'.repeat(10), scene: 'x', maxChars: 15 },
  { core: '  核心  ', maxChars: '100', sceneId: 'unknown' },
]) add('composePersonaLayers', { opts: o });
for (const t of [CORE, '无标题正文\n# H1 （二代）\n二代内容\n### H3（reserved）\nv1 内容', '', '#没空格不是标题\n## 〔2代〕  多  空格  ']) { add('parseRoleSections', { text: t }); add('selectRoleText', { text: t, mode: 'v2' }); add('selectRoleText', { text: t, mode: 'v1' }); }

// ── token budget ────────────────────────────────────────────────────────────
for (const t of ['¥8', '￥8.5', '8元', '8 CNY', '  ', '1,234.5', 'abc', '0', '-3', '8.123456', null]) add('parseCnyText', { input: t });
for (const t of ['8000000', '8M', '8m', '8,000,000', '2万', '1.5亿', '3k tokens', '10个', 'x1', '0', '', '1.0000004']) add('parseTokenText', { input: t });
for (const v of [null, 8, '¥9', 'bad', { value: '2万', unit: 'tokens' }, { value: 5, unit: 'cny' }, { cny: '3', tokens: '1k' }, { yuan: 2, token: 50.6 }, [1], { cny: -1, tokens: 0 }, { tokens: 'zzz' }]) add('normalizeLimitPair', { input: v });
for (const v of [null, {}, { limits: { qq: 3, total: { tokens: '1M' } } }, { qq: null, bili: 5 }]) add('normalizeLimits', { input: v });
const usage = { qq: { cost: 6.5, tokens: 900000 }, bili: { cny: 1, totalTokens: 100.4 }, other: { cost: -1, tokens: 'x' } };
add('normalizeUsage', { input: usage });
add('normalizeUsage', { input: null });
const limits = { qq: { cny: 8, tokens: 1000000 }, bili: { cny: 1 }, other: null, total: { cny: 7.5 } };
add('collectHits', { usage, limits, opts: { threshold: 0.8 } });
add('collectHits', { usage, limits, opts: { threshold: 1, scopes: ['qq', 'total'] } });
add('evaluateBudget', { usage, limits, opts: {} });
add('evaluateBudget', { usage, limits, opts: { scopes: ['qq'] } });
add('evaluateBudget', { usage: { qq: { cost: 100 } }, limits: {}, opts: {} });
add('collectAlerts', { usage, limits });
for (const v of [0, 1, 0.125, 1.005, 1234567.891, -5, 'x', 8, 0.005, 2.675]) add('formatMoney', { value: v });
for (const v of [0, 999, 1000, 1234567.6, -3]) add('formatTokens', { value: v });
add('blockMessage', { usage, limits });
add('blockMessage', { usage: {}, limits });
for (const t of [NOW, 1798732800000 - 1, 1798732800000]) add('localDayKey', { now: t });

// ── P2: closureStatus ────────────────────────────────────────────────────────
for (const record of [null, {}, { at: 0 }, { at: NOW - 5 * MIN, reason: 'farewell', summary: '聊完了', nextOpening: '下次问问考试', cooldownUntil: NOW + 15 * MIN, reopenedAt: 0 },
  { at: String(NOW - 30 * MIN), cooldownUntil: NOW - MIN }, { at: NOW, cooldownUntil: NOW }, { at: 'x', reason: null, summary: undefined, cooldownUntil: 'y', reopenedAt: 'z' },
  { at: 1793000000000 - 15 * 3600_000 }, { at: 86_400_000 / 3, reason: 0, summary: 0 }, { at: 1798732800000 - 1, cooldownUntil: 1798732800000 + 1, reopenedAt: NOW }])
  add('closureStatus', { record });

// ── P2 engines (appended so earlier case ids stay stable) ───────────────────
for (const m of [await import('./p2-memory.mjs'), await import('./p2-purpose.mjs')]) m.genCases({ add, NOW, MIN, msg });

fs.writeFileSync(OUT, JSON.stringify({ version: 1, surfcoreCommit: '59ec306', now: NOW, timezone: 'Asia/Shanghai', cases }, null, 1) + '\n');
console.log(`wrote ${cases.length} cases -> ${path.relative(process.cwd(), OUT)}`);
