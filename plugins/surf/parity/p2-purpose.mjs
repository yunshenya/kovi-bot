// SPDX-License-Identifier: GPL-3.0-only
// P2 purpose-engine parity cases/handlers (surfcore src/purpose-engine.js).
// Synthetic names / QQ ids only. Deterministic: clock and RNG come from the
// driver (case.now + case.rng).

const DAY = 86_400_000;

export function genCases({ add, NOW, MIN }) {
  // Asia/Shanghai local clock: 2026-10-26 is UTC+8, so local h:m = UTC (h-8):m.
  const L = (h, m, d = 26) => Date.UTC(2026, 9, d, h - 8, m);
  const H = 60 * MIN;

  // ── localDateKey / parseClock / quiet hours ─────────────────────────────
  for (const now of [NOW, L(0, 0), L(23, 59), L(0, 0, 27), L(8, 30), L(12, 0)]) {
    add('pe.localDateKey', { now });
  }
  for (const [value, fallback] of [
    ['8:00', '08:30'], ['08:00', '08:30'], ['23:59', '08:30'], ['24:00', '08:30'],
    ['7:5', '08:30'], ['07:05', '08:30'], ['', '08:30'], [' 9:30 ', '08:30'],
    ['x', '08:30'], [null, '08:30'], ['bad', '7:00'], ['00:00', 'bad'], [9, '08:30'],
  ]) add('pe.parseClock', { value, fallback });

  const quietCfg = { quietStart: '23:30', quietEnd: '08:30' };
  const noneCfg = { quietStart: '08:00', quietEnd: '08:00' };
  const customCfg = { quietStart: '01:00', quietEnd: '05:00' };
  for (const [now, config] of [
    [L(23, 45), quietCfg], [L(2, 0), quietCfg], [L(8, 29), quietCfg],
    [L(8, 30), quietCfg], [L(12, 0), quietCfg], [L(3, 0), noneCfg],
    [L(2, 0), customCfg], [L(5, 0), customCfg], [L(12, 0), customCfg],
    [L(0, 30), customCfg], [L(23, 0), {}],
  ]) add('pe.inQuietHours', { now, config });

  for (const [now, config] of [
    [L(23, 45), quietCfg], [L(2, 0), quietCfg], [L(8, 30), quietCfg],
    [L(10, 0), quietCfg], [L(3, 0), noneCfg], [L(23, 0), customCfg],
  ]) {
    add('pe.quietEndAfter', { now, config });
    add('pe.nextDayStartAfter', { now, config });
  }

  // ── config ──────────────────────────────────────────────────────────────
  for (const [input, ownerQQ] of [
    [{}, '3287064288'], [null, ''], [{ enabled: false }, ''],
    [{ gapMinMs: -1, gapMaxMs: 1, dailyMax: 999, quietStart: '25:99', quietEnd: '7:5' }, ''],
    [{ ownerUin: '12ab34', gapMinMs: 600000, gapMaxMs: 'x' }, '9999999999999999'],
    [{ initialDelayMinMs: 0, idleThresholdMs: -1, retryMs: 1 }, ''],
    [{ materialWindowHours: 999, biliWindowDays: 0, maxMaterials: 1, minMaterials: 999 }, ''],
    [{ maxAttempts: 0, historyLimit: 1, pendingTtlDays: 0, maxCandidates: 1, promptMaxChars: 1 }, ''],
    [[1, 2, 3], ''],
  ]) add('pe.normalizePurposeConfig', { input, ownerQQ });

  // ── state ───────────────────────────────────────────────────────────────
  for (const now of [NOW, L(0, 0), L(23, 59, 26), L(0, 0, 27)]) add('pe.createPurposeState', { now });

  const rawStates = [
    null, {},
    { day: 'x', countToday: -5, lastRunAt: '17', attempts: 99, drives: { play: 2, connect: -1 } },
    { day: '2026-10-25', countToday: 3, pending: [null, { text: '' }, { text: '有效', id: 'p-x', hits: 2 }] },
    { history: [{ at: 0 }, { at: 123, purpose: 'p', need: 'play', confidence: '0.7' }] },
    { lastSkip: { at: '15', reason: 'x'.repeat(100) }, lastOutcome: 'y'.repeat(40) },
    { observations: [{ key: 'play|养鱼', domain: 'play', object: '养鱼', count: 4, lastAt: NOW - 1000, subjects: ['member', 'bogus'] }] },
    { goals: [{ id: 'g1', owner: 'owner', domain: 'care', intent: '想知道面试结果', object: { type: 'plan', name: '面试' }, confidence: 0.7 }] },
  ];
  for (const raw of rawStates) add('pe.normalizePurposeState', { raw, now: NOW });
  add('pe.normalizePurposeState', { raw: rawStates[3], now: L(10, 0, 27) });

  for (const [state, now] of [
    [{ day: '2026-10-25', countToday: 3, nextFireAt: 1 }, NOW],
    [{ day: '2026-10-26', countToday: 2 }, NOW],
    [{}, NOW],
  ]) add('pe.ensurePurposeDay', { state, now });

  for (const [state, now, rng] of [
    [{}, L(10, 0), []],
    [{}, L(23, 50), [0.5]],
    [{ nextFireAt: 123 }, L(10, 0), []],
    [{}, L(3, 0), [0.0]],
  ]) add('pe.ensurePurposeSchedule', { state, now }, { rng });

  // ── planning ────────────────────────────────────────────────────────────
  for (const [now, lastRunAt, countToday, config, rng] of [
    [L(10, 0), L(8, 0), 0, undefined, [0.5]],
    [L(10, 0), L(10, 0) - DAY, 0, undefined, [0]],
    [L(23, 40), L(23, 0), 0, undefined, [0]],
    [L(14, 0), L(13, 0), 4, { dailyMax: 4, gapMinMs: 150 * MIN, gapMaxMs: 300 * MIN }, [0]],
    [L(10, 0), 0, 0, undefined, [0.5]],
    [L(10, 0), L(8, 0), 0, { gapMinMs: 60000, gapMaxMs: 120000 }, [0.999]],
    [L(10, 0), L(8, 0), 0, { dailyMax: 2, gapMinMs: 300000, gapMaxMs: 'x' }, [0.25]],
  ]) add('pe.planNextFire', { now, lastRunAt, countToday, config }, { rng });

  // ── tick ────────────────────────────────────────────────────────────────
  const tickState = () => ({ day: '2026-10-26', countToday: 0, nextFireAt: NOW - 1000, drives: {}, pending: [], history: [], goals: [], observations: [] });
  const envBase = { enabled: true, modeOk: true, dshReady: true, paused: false, ownerAllowed: true, busy: false, ownerIdleMs: 60 * MIN, friendOk: true, budgetBlocked: false };
  const tickVariants = [
    [{ now: NOW }, {}],
    [{ now: NOW }, { enabled: false }],
    [{ now: NOW }, { modeOk: false }],
    [{ now: NOW }, { dshReady: false }],
    [{ now: NOW }, { paused: true }],
    [{ now: NOW }, { ownerAllowed: false }],
    [{ now: NOW }, { busy: true }],
    [{ now: NOW }, { ownerIdleMs: 5 * MIN }],
    [{ now: NOW }, { ownerIdleMs: -1 }],
    [{ now: NOW }, { ownerIdleMs: 25 * MIN }],
    [{ now: NOW }, { friendOk: false }],
    [{ now: NOW }, { budgetBlocked: true }],
    [{ now: L(3, 0) }, {}],
    [{ now: NOW, countToday: 4 }, {}],
    [{ now: NOW, nextFireAt: NOW + H }, {}],
  ];
  for (const [patch, envPatch] of tickVariants) {
    const st = { ...tickState(), ...patch };
    add('pe.evaluatePurposeTick', { now: patch.now, state: st, env: { ...envBase, ...envPatch } });
  }

  for (const [now, planned] of [
    [NOW, { text: '想知道面试结果', kind: 'care', need: 'play', action: 'ask' }],
    [NOW, null],
    [NOW, {}],
  ]) add('pe.markPurposeDelivered', { state: { countToday: 1, attempts: 2, day: '2026-10-26' }, now, planned });
  for (const [now, reason, nextFireAt] of [
    [NOW, 'busy', 0], [NOW, 'quiet', NOW + H], [NOW, '', NOW + 1],
  ]) add('pe.markPurposeSkip', { state: { lastSkip: null }, now, reason, nextFireAt });

  // ── outcome ─────────────────────────────────────────────────────────────
  const planCare = { kind: 'care', text: '想知道面试结果', sourceId: 'qq:1', need: 'care', action: 'ask' };
  const memoPending = { purpose: '面试结果', kind: 'care', need: 'care', action: 'ask', status: '待续', followUp: '面试完再问一次' };
  const memoDone = { purpose: '面试结果', kind: 'care', status: '完成' };
  const baseOutcomeState = () => ({
    day: '2026-10-26', countToday: 1, lastRunAt: 0, lastOutcome: '', lastPurpose: '', lastText: '',
    attempts: 0, drives: { play: 0.9, connect: 0.9 }, goals: [
      { id: 'g1', owner: 'self', domain: 'care', object: { type: 'plan', name: '面试' }, intent: '想知道面试结果', confidence: 0.6, value: 0.6, urgency: 0.4, risk: 0.05, action: 'ask', status: 'hypothesis', attempts: 0, lastActionAt: 0, expiresAt: NOW + DAY },
    ], pending: [], history: [],
  });
  const outcomeCases = [
    [ 'sent', '主人，面试怎么样啦', memoPending, { ...planCare, goalId: 'g1' } ],
    [ 'sent', '', memoDone, { ...planCare, goalId: 'g1' } ],
    [ 'sent', 'x', null, { ...planCare, goalId: 'g1' } ],
    [ 'silent', '', memoPending, planCare ],
    [ 'silent', '', null, planCare ],
    [ 'failed', '', null, planCare ],
    [ 'delivery-failed', '', null, null ],
  ];
  for (const [outcome, text, memo, planned] of outcomeCases) {
    add('pe.applyPurposeOutcome', { state: baseOutcomeState(), now: NOW, outcome, text, memo, planned }, { rng: [0.5, 0.5] });
  }
  const retryState = { ...baseOutcomeState(), attempts: 1 };
  add('pe.applyPurposeOutcome', { state: retryState, now: NOW, outcome: 'failed', planned: planCare, config: { maxAttempts: 3, retryMs: 15 * MIN } }, { rng: [] });
  const exhausted = { ...baseOutcomeState(), attempts: 3 };
  add('pe.applyPurposeOutcome', { state: exhausted, now: NOW, outcome: 'failed', planned: planCare, config: { maxAttempts: 3, retryMs: 15 * MIN } }, { rng: [0.5] });
  const pendingDone = { ...baseOutcomeState(), pending: [{ text: '面试完再问一次', id: 'p-1', kind: 'curiosity', createdAt: NOW - H }] };
  add('pe.applyPurposeOutcome', { state: pendingDone, now: NOW, outcome: 'sent', memo: memoDone, planned: planCare }, { rng: [0.5] });
  const fromPending = { ...baseOutcomeState(), pending: [{ text: '想知道面试结果', id: 'p-2', kind: 'care', createdAt: NOW - H }] };
  add('pe.applyPurposeOutcome', { state: fromPending, now: NOW, outcome: 'sent', planned: { ...planCare, fromPending: true } }, { rng: [0.5] });

  for (const [state, config] of [
    [{ pending: [null, { text: '' }, { text: 'a', expiresAt: NOW - 1 }, { text: 'b' }], history: [] }, { pendingTtlDays: 1, historyLimit: 10 }],
    [{ pending: Array.from({ length: 25 }, (_, i) => ({ text: 'p' + i })), history: Array.from({ length: 70 }, (_, i) => ({ at: i })) }, { historyLimit: 20 }],
    [{}, {}],
  ]) add('pe.prunePurposeState', { state, now: NOW, config });

  // ── materials ───────────────────────────────────────────────────────────
  const owner = '3287064288';
  const conversations = [
    {
      key: 'private:' + owner,
      recentMessages: [
        { text: '明天面试有点紧张', isOwner: true, time: NOW - 2 * H },
        { text: '[拍一拍] xxx 戳了戳 你', isOwner: true, time: NOW - 3 * H },
        { text: '加我 123456789 聊', isOwner: true, time: NOW - 4 * H },
        { text: '早早', isSelf: true, time: NOW - 5 * H },
        { text: '很久以前', isOwner: true, time: NOW - 100 * H },
      ],
      activeTopics: [{ text: '周末去哪玩', lastMentionAt: NOW - H }],
      pendingThoughts: [{ text: '想问主人周末有没有空', motivation: 'curiosity', createdAt: NOW - 30 * MIN }],
    },
    {
      key: 'group:456',
      recentMessages: [
        { text: '小肥鱼你看过那个养鱼游戏吗', sender: '群友A', time: NOW - H },
        { text: '回头我发你', isSelf: true, time: NOW - 35 * MIN },
        { text: '无关紧要的一句', sender: '群友B', time: NOW - 34 * MIN },
      ],
    },
    { key: 'group:457', recentMessages: [{ text: '你好', sender: '乙', time: NOW - 2 * H }] },
    { key: 'group:458', recentMessages: [{ text: '在吗', sender: '丙', time: NOW - 3 * H }] },
    { key: 'group:459', recentMessages: [{ text: '哦', sender: '丁', time: NOW - 4 * H }] },
  ];
  const biliEntries = [
    { id: 'v1', type: 'video', title: '养鱼游戏实况', text: '好想玩这个', bvid: 'BV1xx', score: 14, favorite: true, at: new Date(NOW - DAY).toISOString() },
    { id: 'd1', type: 'dynamic', text: '今天发了一条动态', at: new Date(NOW - 2 * DAY).toISOString() },
    { id: 'v-old', type: 'video', title: '太老了', text: '旧视频', at: new Date(NOW - 30 * DAY).toISOString() },
    { id: 'v-bad', type: 'weird', title: 'x', text: 'y', at: NOW - H },
    { id: 'v-num', type: 'thought', title: '', text: '一个想法', at: NOW - 3 * H },
  ];
  const memoryRecords = [
    { id: 'm1', title: '和主人', text: '第一次一起看番', importance: 70, emotional: 8, pinned: true, lastSeenAt: NOW - DAY },
    { id: 'm2', text: '不重要的小事', importance: 5, lastSeenAt: NOW - DAY },
    { id: 'm3', text: '很久以前的重要事', importance: 80, lastSeenAt: NOW - 60 * DAY },
    { id: 'm4', title: '约定', text: '说好一起看番', importance: 90, emotional: 8, pinned: true, anchor: true, createdAt: NOW - 400 * DAY },
  ];
  add('pe.collectMaterials', { now: NOW, ownerUin: owner, roleName: '小肥鱼', conversations, biliEntries, memoryRecords });
  add('pe.collectMaterials', { now: NOW, ownerUin: '', roleName: '', conversations: null, biliEntries: null, memoryRecords: null });
  add('pe.collectMaterials', { now: NOW, ownerUin: '123', roleName: '小肥鱼', conversations: [], biliEntries: [], memoryRecords: [memoryRecords[3]] });
  add('pe.collectMaterials', { now: NOW, ownerUin: owner, roleName: '小肥鱼', conversations: { ['private:' + owner]: conversations[0], 'group:9': conversations[1] }, biliEntries: [], memoryRecords: [] });

  // ── similarity ──────────────────────────────────────────────────────────
  for (const [a, b] of [
    ['明天面试结果', '明天面试结果'], ['明天面试结果', '完全无关的另一句'],
    ['想跟主人说说养鱼游戏', '想跟主人说说养鱼'], ['', 'x'], ['abc', 'abc'],
    ['小肥鱼插件', '插件小肥鱼'],
  ]) add('pe.textSimilarity', { a, b });
  for (const [text, history, threshold] of [
    ['明天面试结果', [{ planned: '明天面试结果' }], 0.55],
    ['明天面试结果', [{ purpose: '完全无关' }], 0.55],
    ['', [{ purpose: 'x' }], 0.55],
    ['养鱼游戏', [{ text: '想跟主人说说养鱼游戏' }], 0.5],
    ['abc', [], 0.55],
    ['想问问周末', [{ planned: '想问问周末去哪玩' }], 0.55],
  ]) add('pe.isDuplicateText', { text, history, threshold });

  // ── drives / persona / appraisal ────────────────────────────────────────
  for (const input of [null, {}, { play: 2, connect: -1, care: 'x' }, { install: 0.5 }, [1]]) add('pe.normalizeDrives', { input });
  for (const text of ['想玩这个游戏', '装个插件试试', '普通的一句话', '', '小肥鱼和主人一起看番', 'AI 插件原理', '想吃好吃的']) add('pe.needAffinity', { text });
  const personaText = '小咪是个黏人的孩子，爱玩游戏，好奇心强，喜欢折腾插件，也爱跟主人分享看到的东西。';
  for (const text of [personaText, '', '冷静理性的助手', null]) add('pe.analyzePersona', { text });

  const cuesBase = { text: 'x', title: '', selfRef: false, cues: { positive: false, negative: false, arousal: 0.4 } };
  const appraiseCases = [
    [{ ...cuesBase, text: '人类和机器人的爱情，想起自己和主人', selfRef: true }, 'identity', NOW - 20 * H],
    [{ ...cuesBase, text: '别人都在玩，好羡慕' }, 'play', NOW],
    [{ ...cuesBase, text: '主人面试压力很大，有点担心', cues: { positive: false, negative: true, arousal: 0.4 } }, 'care', NOW],
    [{ ...cuesBase, text: '这个插件原理是什么' }, 'install', NOW],
    [{ ...cuesBase, text: '这个游戏笑死我了', cues: { positive: true, negative: false, arousal: 0.85 } }, 'play', NOW],
    [{ ...cuesBase, text: '今天没什么事' }, 'share', NOW - 20 * H],
    [{ ...cuesBase, text: '想主人了' }, 'connect', NOW],
    [{ ...cuesBase, text: '今天很开心' }, 'share', NOW - 20 * H],
    [null, 'share', NOW],
  ];
  for (const [material, need, lastMasterAt] of appraiseCases) {
    add('pe.appraiseMaterial', { material, need, now: NOW, lastMasterAt });
  }

  for (const [drives, need, action, outcome] of [
    [{ play: 0.9, connect: 0.9 }, 'play', 'invite', 'sent'],
    [{ play: 0.9 }, 'play', '', 'silent'],
    [{ connect: 0.9 }, 'connect', 'confide', 'sent'],
    [{}, 'care', 'ask', 'failed'],
    [null, '', '', undefined],
  ]) add('pe.satisfyDrives', { drives, need, action, outcome });

  add('pe.deriveDrives', { drives: {}, drivesAt: NOW - 10 * H, materials: [], now: NOW, lastMasterAt: NOW - 20 * H });
  add('pe.deriveDrives', { drives: { play: 0.9, connect: 0.1 }, drivesAt: NOW - 30 * H, materials: [], now: NOW, lastMasterAt: NOW - 20 * H });
  add('pe.deriveDrives', { drives: {}, drivesAt: 0, materials: [{ title: '游戏', text: '想玩', needAffinity: { play: 1 } }], now: NOW, lastMasterAt: 0, personaBias: { connect: 0.2 } });
  add('pe.deriveDrives', { drives: {}, drivesAt: NOW, materials: Array.from({ length: 30 }, () => ({ text: '插件' })), now: NOW, lastMasterAt: NOW });

  // ── goals ───────────────────────────────────────────────────────────────
  const obsMat = [
    { id: 'o1', source: 'qq', kind: 'owner', at: NOW - H, text: '明天面试有点紧张' },
    { id: 'o2', source: 'qq', kind: 'owner', at: NOW - 2 * H, text: '你昨天睡得好吗' },
    { id: 's1', source: 'qq', kind: 'self', at: NOW - 7100000, meta: { key: 'private:' + owner }, text: '睡得好呀' },
    { id: 'v1', source: 'bili', kind: 'video', at: NOW - DAY, title: '养鱼游戏', text: '好想玩', meta: { favorite: true, score: 14 } },
    { id: 'v2', source: 'bili', kind: 'video', at: NOW - 2 * DAY, title: '普通视频', text: '一般般', meta: { score: 0 } },
    { id: 't1', source: 'thought', kind: 'thought', at: NOW - 10 * MIN, text: '想问主人周末有没有空', meta: { motivation: 'curiosity' } },
    { id: 'm1', source: 'memory', kind: 'memory', at: NOW - DAY, text: '第一次一起看番' },
  ];
  const oldObs = [{ key: 'play|养鱼游戏', domain: 'play', object: '养鱼游戏', count: 1, lastAt: NOW - H, subjects: ['member'], positive: 0, negative: 0, seenIds: ['v1'] }];
  add('pe.updateObservations', { observations: [], materials: obsMat, now: NOW, drives: {} });
  add('pe.updateObservations', { observations: oldObs, materials: obsMat, now: NOW, drives: {} });
  add('pe.updateObservations', { observations: oldObs, materials: obsMat, now: NOW + 40 * DAY, drives: {} });
  add('pe.updateObservations', { observations: [null, { key: '' }, { key: 'x', domain: 'bogus', count: 200 }], materials: [], now: NOW, drives: {} });

  const goalsIn = [
    { id: 'g1', owner: 'self', domain: 'care', object: { type: 'plan', name: '面试' }, intent: '想知道面试结果', confidence: 0.6, value: 0.7, urgency: 0.4, risk: 0.05, action: 'ask', status: 'hypothesis', attempts: 1, lastActionAt: NOW - H, expiresAt: NOW + DAY },
    { id: 'g2', owner: 'owner', domain: 'connect', object: { type: 'topic', name: '周末' }, intent: '想接上主人说的周末', confidence: 0.8, value: 0.8, urgency: 0.6, risk: 0.05, action: 'ask', status: 'active', attempts: 0, lastActionAt: 0, expiresAt: NOW + DAY },
    { id: 'g3', owner: 'self', domain: 'care', object: { type: 'plan', name: '考试' }, intent: '想知道考试结果', confidence: 0.3, value: 0.4, urgency: 0.2, risk: 0.1, action: 'ask', status: 'expired', attempts: 0, lastActionAt: 0, expiresAt: NOW + DAY },
    { id: 'g4', owner: 'media', domain: 'install', object: { type: 'plugin', name: '插件' }, intent: '看到插件视频', confidence: 0.4, value: 0.5, urgency: 0.3, risk: 0.55, action: 'ask', status: 'active', attempts: 0, lastActionAt: 0, expiresAt: NOW - 1 },
    { id: 'bad', owner: 'x', domain: 'nope', intent: '', object: null },
    null,
  ];
  for (const goals of [goalsIn, [], null, [{ id: 'g1', owner: 'owner', domain: 'care', intent: '想知道面试结果', object: '面试' }]]) {
    add('pe.normalizeGoals', { goals, now: NOW });
  }
  add('pe.applyGoalFeedback', { goals: goalsIn, materials: [{ kind: 'owner', at: NOW - 30 * MIN, text: '好啊，一起聊聊' }], now: NOW });
  add('pe.applyGoalFeedback', { goals: goalsIn, materials: [{ kind: 'owner', at: NOW - 30 * MIN, text: '不要，没空' }], now: NOW });
  add('pe.applyGoalFeedback', { goals: goalsIn, materials: [{ kind: 'owner', at: NOW - 30 * MIN, text: '嗯' }], now: NOW });
  add('pe.applyGoalFeedback', { goals: [{ ...goalsIn[0], attempts: 2, lastActionAt: NOW - 30 * H }], materials: [], now: NOW });
  for (const goals of [goalsIn, [], null]) add('pe.pruneGoals', { goals, now: NOW });

  add('pe.goalToCandidate', { goal: goalsIn[0] });
  add('pe.goalToCandidate', { goal: null });
  add('pe.goalToCandidate', { goal: { id: 'g', owner: 'bogus', domain: 'play', object: { name: '游戏' }, intent: 'x', action: 'weird', confidence: 2, value: -1, risk: 'x' } });

  const formCases = [
    { materials: obsMat, goals: [], observations: [], drives: {}, now: NOW, lastMasterAt: NOW - 20 * H, roleName: '小肥鱼' },
    { materials: obsMat, goals: goalsIn, observations: oldObs, drives: { play: 0.6 }, now: NOW, lastMasterAt: NOW - 20 * H, roleName: '小肥鱼' },
    { materials: [], goals: [], observations: [], drives: {}, now: NOW, persona: { traits: [{ need: 'connect', label: '陪', hits: 2, bias: 0.14 }], bias: { connect: 0.14 }, text: '黏人', hasText: true } },
    { materials: [], goals: [], observations: [], drives: {}, now: NOW, persona: { traits: [], bias: {}, text: '温柔', hasText: true } },
    { materials: [], goals: [], observations: [], drives: {}, now: NOW },
  ];
  for (const c of formCases) add('pe.formGoalHypotheses', c);

  const convGroup = [{
    key: 'group:1',
    recentMessages: [
      { text: '兄弟们，那个养鱼游戏怎么玩啊，联机好有意思', sender: '群友A', time: NOW - 10 * MIN },
      { text: '我也在玩，抽卡挺爽的', sender: '群友B', time: NOW - 8 * MIN },
    ],
  }];
  const biliVids = [
    { id: 'v1', type: 'video', title: '小肥鱼的DSH插件真的好用', text: '装上之后刷B站顺手多了', score: 18, favorite: true, at: new Date(NOW - H).toISOString() },
    { id: 'v2', type: 'video', title: '人类和机器人的爱情', text: '看着看着就想起自己和主人', score: 9, at: new Date(NOW - 2 * H).toISOString() },
  ];
  const packet = { items: [
    { id: 'v1', source: 'bili', kind: 'video', at: NOW - H, title: '小肥鱼的DSH插件真的好用', text: '装上之后刷B站顺手多了', needAffinity: { install: 1, identity: 0.4 } },
    { id: 'v2', source: 'bili', kind: 'video', at: NOW - 2 * H, title: '人类和机器人的爱情', text: '看到人机爱情想起主人', needAffinity: { identity: 1, connect: 0.4 } },
  ] };
  add('pe.minePurposeSeeds', { materials: obsMat, now: NOW, roleName: '小肥鱼', config: {}, drives: {}, history: [], lastMasterAt: NOW - 20 * H });
  add('pe.minePurposeSeeds', { materials: obsMat, now: NOW, roleName: '', config: {}, drives: {}, history: [], lastMasterAt: NOW - 20 * H });
  add('pe.minePurposeSeeds', { materials: [], now: NOW, roleName: '小肥鱼' });
  add('pe.minePurposeSeeds', { materials: packet.items, now: NOW, roleName: '小肥鱼', drives: { play: 0.6 } });
  add('pe.minePurposeSeeds', { materials: [{ id: 'm', kind: 'member', text: '小肥鱼你觉得呢？', at: NOW - MIN }, { id: 't', kind: 'thought', source: 'bili', text: '想试试那个', at: NOW - MIN }, { id: 'd', kind: 'dynamic', text: '今天发动态', at: NOW - MIN }], now: NOW, roleName: '小肥鱼' });

  const seeds = [
    { id: 'a', kind: 'share', text: '想跟主人说说养鱼游戏', sourceId: 'bili:1', weight: 1.2, need: 'share', topic: '养鱼游戏' },
    { id: 'b', kind: 'care', text: '想知道主人面试后来怎么样', sourceId: 'qq:1', weight: 1.1, need: 'care', topic: '面试' },
  ];
  const selHistory = [{ at: NOW, outcome: 'sent', planned: '想跟主人说说养鱼游戏', sourceId: 'bili:1', purpose: '聊聊养鱼', text: '主人，那个养鱼游戏…', need: 'share', kind: 'share' }];
  add('pe.selectPurpose', { seeds, goals: [], pending: [], history: [], now: NOW, drives: {}, config: {}, lastMasterAt: NOW - H }, { rng: [0.1, 0.1] });
  add('pe.selectPurpose', { seeds, goals: [], pending: [], history: [], now: NOW, drives: {}, config: {}, lastMasterAt: NOW - H }, { rng: [0.99, 0.99] });
  add('pe.selectPurpose', { seeds, goals: [], pending: [], history: selHistory, now: NOW, drives: {}, config: { maxCandidates: 6 }, lastMasterAt: NOW - H }, { rng: [0.1, 0.1] });
  add('pe.selectPurpose', { seeds, goals: [], pending: [{ text: '想问主人周末有没有空', kind: 'curiosity', id: 'p1' }], history: [], now: NOW, drives: {}, config: {}, lastMasterAt: NOW - H }, { rng: [0.1, 0.1] });
  add('pe.selectPurpose', { seeds, goals: [], pending: [{ text: '想问主人周末有没有空', kind: 'curiosity', id: 'p1' }], history: [], now: NOW, drives: {}, config: {}, lastMasterAt: NOW - H }, { rng: [0.7, 0.1] });
  add('pe.selectPurpose', { seeds: [seeds[0]], goals: [], pending: [], history: selHistory, now: NOW, drives: {}, config: {}, lastMasterAt: NOW - H }, { rng: [0.1] });
  add('pe.selectPurpose', { seeds: [], goals: [goalsIn[0], goalsIn[1]], pending: [], history: [], now: NOW, drives: { care: 0.5 }, config: {}, lastMasterAt: NOW - H }, { rng: [0.1, 0.1] });
  add('pe.selectPurpose', { seeds: [], goals: goalsIn, pending: [], history: [], now: NOW, drives: {}, config: { maxCandidates: 3 }, lastMasterAt: NOW - H }, { rng: [0.5, 0.5] });

  // ── prompt / memo ───────────────────────────────────────────────────────
  const promptMaterials = [
    { source: 'qq', kind: 'owner', at: NOW - H, text: '明天面试有点紧张', who: '主人' },
    { source: 'bili', kind: 'video', at: NOW - DAY, title: '养鱼游戏', text: '好想玩' },
    { kind: 'member', at: NOW - 2 * H, text: '群里说的', who: '甲' },
  ];
  const promptCandidates = [
    { kind: 'care', need: 'care', action: 'ask', text: '想知道主人面试后来怎么样', confidence: 0.7, goalOwner: 'self' },
    { kind: 'ask', need: 'play', action: 'invite', text: '想拉主人一起玩养鱼游戏', confidence: 0.4 },
  ];
  add('pe.formatMaterialLine', { material: promptMaterials[0], now: NOW });
  add('pe.formatMaterialLine', { material: promptMaterials[1], now: NOW });
  add('pe.formatMaterialLine', { material: promptMaterials[2], now: NOW });
  add('pe.formatMaterialLine', { material: { source: 'bili', kind: 'thought', at: NOW + 10 * MIN, text: '想到一件事' }, now: NOW });
  add('pe.formatMaterialLine', { material: { kind: 'memory', at: NOW - 3 * DAY, text: '旧事' }, now: NOW });
  add('pe.formatMaterialLine', { material: null, now: NOW });

  add('pe.buildPurposePrompt', {
    now: NOW, mode: 'reserved2', ownerUin: owner, ownerName: '主人', token: 'tok-123',
    contextBlocks: ['【当前角色】小咪'], materials: promptMaterials, candidates: promptCandidates,
    selected: { ...promptCandidates[0], emotion: 'worried', emotionLabel: '担心', evidence: '主人说的', risk: 0.05, confidence: 0.7 },
    pending: [{ text: '周末想出去玩', kind: 'share' }], history: selHistory, drives: { connect: 0.8, play: 0.4 },
  });
  add('pe.buildPurposePrompt', {
    now: NOW, mode: 'chat', ownerUin: '', ownerName: '', materials: promptMaterials, candidates: promptCandidates,
    selected: { ...promptCandidates[1], emotion: 'content', emotionLabel: '平静', risk: 0.6, confidence: 0.3 },
    pending: [], history: [], drives: {},
  });
  add('pe.buildPurposePrompt', {
    now: NOW, mode: 'reserved2', ownerUin: owner, token: '',
    materials: Array.from({ length: 80 }, (_, i) => ({ source: 'qq', kind: 'member', at: NOW - i * MIN, text: '第' + i + '条素材，' + '很长的内容'.repeat(20) })),
    candidates: [{ kind: 'share', text: '随便说说' }], selected: { kind: 'share', text: '随便说说' },
  });
  add('pe.buildPurposePrompt', { now: NOW, selected: { goalOwner: 'member', text: '群里在聊游戏', need: 'play', action: 'share' } });

  for (const text of [
    '说了一堆\n【目的】想问问面试结果\n【类型】关心\n【状态】待续\n【待续】面试完再问一次',
    '【目的】无\n【状态】跳过',
    '【目的】分享一个小发现【类型】分享【状态】完成',
    '【需求】关心\n【目的】问问情况',
    '【情绪】有点担心\n【目的】问问',
    '没什么特别的', '', null,
    '【目的】x'.repeat(40),
  ]) add('pe.parsePurposeMemo', { text });

  // ── pending / summary ───────────────────────────────────────────────────
  add('pe.addPendingPurpose', { state: { pending: [] }, text: '想问主人周末有没有空', kind: 'curiosity', now: NOW, config: {} });
  add('pe.addPendingPurpose', { state: { pending: [{ text: '想问主人周末有没有空', id: 'p-a', kind: 'curiosity', hits: 1, createdAt: NOW - H }] }, text: '想问主人周末有没有空呀', kind: 'curiosity', now: NOW, config: {} });
  add('pe.addPendingPurpose', { state: { pending: [] }, text: '无', now: NOW });
  add('pe.addPendingPurpose', { state: { pending: [] }, text: '', now: NOW });
  add('pe.addPendingPurpose', { state: { pending: Array.from({ length: 15 }, (_, i) => ({ text: '旧事' + i, id: 'p' + i })) }, text: '新的事', now: NOW, config: { pendingTtlDays: 1 } });

  add('pe.resolvePendingPurpose', { state: { pending: [{ text: '想问主人周末有没有空', id: 'p1' }] }, text: '周末有没有空' });
  add('pe.resolvePendingPurpose', { state: { pending: [{ text: '想问主人周末有没有空', id: 'p1' }] }, text: '完全不同' });
  add('pe.resolvePendingPurpose', { state: { pending: [] }, text: 'x' });
  add('pe.resolvePendingPurpose', { state: { pending: [{ text: 'a' }] }, text: '' });

  const summaryState = () => ({
    day: '2026-10-26', countToday: 2, lastRunAt: NOW - H, lastAttemptAt: NOW - H, lastSentAt: NOW - H,
    lastOutcome: 'sent', lastPurpose: '聊聊面试', lastText: '面试怎么样', lastEmotion: 'worried',
    lastEmotionText: '有点担心', lastGoalId: 'g1', lastMaterialCount: 5, lastCandidateCount: 3,
    nextFireAt: NOW + H, attempts: 0, drives: { connect: 0.8, play: 0.4, care: 0.3 },
    goals: goalsIn, observations: oldObs,
    pending: [{ text: '周末想出去玩', kind: 'share', need: 'connect', action: 'share', emotion: 'content', hits: 1, createdAt: NOW - H, expiresAt: NOW + DAY }],
    history: [{ at: NOW - H, outcome: 'sent', kind: 'care', need: 'care', action: 'ask', emotion: '', purpose: '聊聊面试', text: '面试怎么样' }],
    lastSkip: { at: NOW - 2 * H, reason: 'busy' },
  });
  add('pe.summarizePurposeState', { state: summaryState(), now: NOW });
  add('pe.summarizePurposeState', { state: { drives: {}, goals: [], observations: [], pending: [], history: [] }, now: NOW });
  add('pe.summarizePurposeState', { state: {}, now: NOW });

  // ── multi-step scripted runs ────────────────────────────────────────────
  const scriptEnv = { enabled: true, modeOk: true, dshReady: true, paused: false, ownerAllowed: true, busy: false, ownerIdleMs: 60 * MIN, friendOk: true, budgetBlocked: false };
  add('pe.purposeScript', {
    fresh: true, now: NOW, env: scriptEnv,
    config: { gapMinMs: 150 * MIN, gapMaxMs: 300 * MIN, initialDelayMinMs: 30 * MIN, dailyMax: 4, quietStart: '23:30', quietEnd: '08:30', retryMs: 15 * MIN, maxAttempts: 3 },
    steps: [
      ['ensureSchedule', NOW],
      ['tick', NOW],
      ['tick', L(23, 40)],
      ['tick', L(8, 31, 27)],
      ['deliver', L(8, 31, 27), { kind: 'care', text: '想知道主人面试结果', sourceId: 'qq:1', need: 'care', action: 'ask' }],
      ['outcome', L(8, 31, 27), 'sent', '主人，面试怎么样啦', { purpose: '面试结果', kind: 'care', need: 'care', action: 'ask', status: '待续', followUp: '面试完再问' }, { kind: 'care', text: '想知道主人面试结果', sourceId: 'qq:1', need: 'care', action: 'ask' }],
      ['tick', L(9, 0, 27)],
      ['deliver', L(9, 0, 27), { kind: 'care', text: '面试完再问', fromPending: true }],
      ['outcome', L(9, 0, 27), 'silent', '', { purpose: '无', need: 'care', status: '跳过' }, { kind: 'care', text: '面试完再问', fromPending: true }],
      ['tick', L(12, 0, 27)],
    ],
    rng: [0.5, 0.5, 0.3, 0.7, 0.2, 0.9, 0.4],
  });
  add('pe.purposeScript', {
    fresh: true, now: L(10, 0), env: scriptEnv,
    config: { gapMinMs: 60 * MIN, gapMaxMs: 120 * MIN, initialDelayMinMs: 30 * MIN, dailyMax: 1, quietStart: '23:30', quietEnd: '08:30', retryMs: 15 * MIN, maxAttempts: 2 },
    steps: [
      ['ensureSchedule', L(10, 0)],
      ['tick', L(10, 30)],
      ['deliver', L(10, 30), { kind: 'share', text: '分享小事' }],
      ['outcome', L(10, 30), 'failed', '', null, { kind: 'share', text: '分享小事' }],
      ['tick', L(10, 45)],
      ['deliver', L(10, 45), { kind: 'share', text: '分享小事' }],
      ['outcome', L(10, 45), 'sent', '主人看这个', { purpose: '分享小事', kind: 'share', status: '完成' }, { kind: 'share', text: '分享小事' }],
      ['tick', L(11, 0)],
    ],
    rng: [0.5, 0.5, 0.5, 0.5],
  });
  add('pe.purposeScript', {
    fresh: true, now: NOW, env: { ...scriptEnv, ownerIdleMs: 5 * MIN },
    steps: [
      ['ensureSchedule', NOW],
      ['tick', NOW],
      ['skip', NOW, 'owner-active', NOW + 20 * MIN],
      ['tick', NOW + 20 * MIN],
    ],
    rng: [0.5],
  });
}

export async function handlers({ src }) {
  const pe = await import(src('purpose-engine.js'));
  const nowOf = (a, c) => (a.now ?? c.now);
  return {
    'pe.localDateKey': (a, c) => pe.localDateKey(nowOf(a, c)),
    'pe.parseClock': (a) => pe.parseClock(a.value, a.fallback),
    'pe.inQuietHours': (a, c) => pe.inQuietHours(nowOf(a, c), a.config),
    'pe.quietEndAfter': (a, c) => pe.quietEndAfter(nowOf(a, c), a.config),
    'pe.nextDayStartAfter': (a, c) => pe.nextDayStartAfter(nowOf(a, c), a.config),
    'pe.normalizePurposeConfig': (a) => pe.normalizePurposeConfig(a.input, { ownerQQ: a.ownerQQ ?? '' }),
    'pe.createPurposeState': (a, c) => pe.createPurposeState(nowOf(a, c)),
    'pe.normalizePurposeState': (a, c) => pe.normalizePurposeState(a.raw ?? undefined, nowOf(a, c)),
    'pe.ensurePurposeDay': (a, c) => pe.ensurePurposeDay(a.state, nowOf(a, c)),
    'pe.ensurePurposeSchedule': (a, c) => {
      pe.ensurePurposeSchedule(a.state, { now: nowOf(a, c), config: a.config, random: Math.random });
      return a.state;
    },
    'pe.planNextFire': (a, c) => pe.planNextFire({ now: nowOf(a, c), config: a.config, lastRunAt: a.lastRunAt, countToday: a.countToday, random: Math.random }),
    'pe.evaluatePurposeTick': (a, c) => pe.evaluatePurposeTick({ now: nowOf(a, c), config: a.config, state: a.state, env: a.env, random: Math.random }),
    'pe.markPurposeDelivered': (a, c) => {
      pe.markPurposeDelivered(a.state, { now: nowOf(a, c), planned: a.planned });
      return a.state;
    },
    'pe.markPurposeSkip': (a, c) => {
      pe.markPurposeSkip(a.state, { now: nowOf(a, c), reason: a.reason, nextFireAt: a.nextFireAt });
      return a.state;
    },
    'pe.applyPurposeOutcome': (a, c) => {
      pe.applyPurposeOutcome(a.state, { now: nowOf(a, c), config: a.config, outcome: a.outcome, text: a.text, memo: a.memo, planned: a.planned, random: Math.random });
      return a.state;
    },
    'pe.prunePurposeState': (a, c) => {
      pe.prunePurposeState(a.state, { now: nowOf(a, c), config: a.config });
      return a.state;
    },
    'pe.collectMaterials': (a, c) => pe.collectMaterials({ ...a, now: nowOf(a, c) }),
    'pe.textSimilarity': (a) => pe.textSimilarity(a.a, a.b),
    'pe.isDuplicateText': (a) => pe.isDuplicateText(a.text, a.history, a.threshold),
    'pe.normalizeDrives': (a) => pe.normalizeDrives(a.input),
    'pe.needAffinity': (a) => pe.needAffinity(a.text),
    'pe.analyzePersona': (a) => pe.analyzePersona(a.text),
    'pe.appraiseMaterial': (a, c) => pe.appraiseMaterial({ material: a.material, need: a.need, now: nowOf(a, c), lastMasterAt: a.lastMasterAt }),
    'pe.satisfyDrives': (a) => pe.satisfyDrives(a.drives, { need: a.need, action: a.action, outcome: a.outcome }),
    'pe.deriveDrives': (a, c) => pe.deriveDrives({ ...a, now: nowOf(a, c) }),
    'pe.updateObservations': (a, c) => pe.updateObservations(a.observations, a.materials, nowOf(a, c), a.drives),
    'pe.normalizeGoals': (a, c) => pe.normalizeGoals(a.goals, nowOf(a, c)),
    'pe.applyGoalFeedback': (a, c) => pe.applyGoalFeedback(a.goals, a.materials, nowOf(a, c)),
    'pe.pruneGoals': (a, c) => pe.pruneGoals(a.goals, nowOf(a, c)),
    'pe.formGoalHypotheses': (a, c) => pe.formGoalHypotheses({ ...a, now: nowOf(a, c) }),
    'pe.goalToCandidate': (a) => pe.goalToCandidate(a.goal),
    'pe.minePurposeSeeds': (a, c) => pe.minePurposeSeeds({ ...a, now: nowOf(a, c) }),
    'pe.selectPurpose': (a, c) => pe.selectPurpose({ ...a, now: nowOf(a, c), random: Math.random }),
    'pe.formatMaterialLine': (a, c) => pe.formatMaterialLine(a.material, nowOf(a, c)),
    'pe.buildPurposePrompt': (a, c) => pe.buildPurposePrompt({ ...a, now: nowOf(a, c) }),
    'pe.parsePurposeMemo': (a) => pe.parsePurposeMemo(a.text),
    'pe.addPendingPurpose': (a, c) => {
      const entry = pe.addPendingPurpose(a.state, { text: a.text, kind: a.kind, need: a.need, action: a.action, emotion: a.emotion, now: nowOf(a, c), config: a.config });
      return { entry: entry ?? null, pending: a.state.pending };
    },
    'pe.resolvePendingPurpose': (a) => {
      const removed = pe.resolvePendingPurpose(a.state, a.text);
      return { removed: removed ?? null, pending: a.state.pending };
    },
    'pe.summarizePurposeState': (a, c) => pe.summarizePurposeState(a.state, { config: a.config, now: nowOf(a, c) }),
    'pe.purposeScript': (a, c) => {
      const s = a.fresh ? pe.createPurposeState(nowOf(a, c)) : a.state;
      const out = [];
      for (const step of a.steps) {
        const [op, ...rest] = step;
        let result = null;
        if (op === 'ensureSchedule') {
          pe.ensurePurposeSchedule(s, { now: rest[0], config: a.config, random: Math.random });
        } else if (op === 'tick') {
          const env = { ...(a.env || {}), ...(rest[1] || {}) };
          result = pe.evaluatePurposeTick({ now: rest[0], config: a.config, state: s, env, random: Math.random });
        } else if (op === 'deliver') {
          pe.markPurposeDelivered(s, { now: rest[0], planned: rest[1] });
        } else if (op === 'outcome') {
          pe.applyPurposeOutcome(s, { now: rest[0], config: a.config, outcome: rest[1], text: rest[2], memo: rest[3], planned: rest[4], random: Math.random });
        } else if (op === 'skip') {
          pe.markPurposeSkip(s, { now: rest[0], reason: rest[1], nextFireAt: rest[2] });
        } else {
          throw new Error('unknown op ' + op);
        }
        out.push({ op, result, state: JSON.parse(JSON.stringify(s)) });
      }
      return out;
    },
  };
}
