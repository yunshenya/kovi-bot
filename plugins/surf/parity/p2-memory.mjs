// SPDX-License-Identifier: GPL-3.0-only
// P2 memory-card parity cases + handlers (M27). Port of surfcore
// src/memory-card.js (baseline 59ec306). Pure functions only; the store-backed
// ones (load/save/archive/maintain/…) are covered by Rust unit tests.
//
// All names / ids / texts are invented for testing: 甲/乙/芸汐, QQ ids 10001+.

const DAY = 24 * 60 * 60 * 1000;

/** A memory record with surfcore's full field set. */
function mkRec(o = {}) {
  const createdAt = o.createdAt ?? new Date(1_793_000_000_000 - DAY).toISOString();
  return {
    id: o.id ?? `mem_${o.n ?? 1}`,
    source: o.source ?? 'qq-group',
    sourceId: o.sourceId ?? '',
    platform: o.platform ?? 'qq',
    scope: o.scope ?? 'qq',
    kind: o.kind ?? 'event',
    title: o.title ?? '',
    text: o.text ?? '一条普通的记忆文本',
    detail: o.detail ?? '',
    tags: o.tags ?? [],
    importance: o.importance ?? 30,
    importanceReasons: o.importanceReasons ?? [],
    emotional: o.emotional ?? 0,
    pinned: o.pinned ?? false,
    anchor: o.anchor ?? o.pinned ?? false,
    clarity: o.clarity ?? 'clear',
    createdAt,
    lastSeenAt: o.lastSeenAt ?? createdAt,
    decaySteps: o.decaySteps ?? 0,
    recallCount: o.recallCount ?? 0,
    speaker: o.speaker ?? '',
    groupId: o.groupId ?? '',
    private: o.private ?? false,
    manual: o.manual ?? false,
    sensitive: o.sensitive ?? false,
    fullArchivedAt: o.fullArchivedAt ?? '',
    botReply: o.botReply ?? '',
    isSelf: o.isSelf ?? false,
    conversationKey: o.conversationKey ?? '',
    initialTier: o.initialTier ?? '',
    initialProbability: o.initialProbability ?? 0,
    isInitial: o.isInitial ?? false,
    firstMet: o.firstMet ?? false,
    mergedFrom: o.mergedFrom ?? [],
  };
}

/** A card with surfcore's full shape. */
function mkCard(o = {}, now = 1_793_000_000_000) {
  const ts = new Date(now).toISOString();
  return {
    version: 1,
    createdAt: o.createdAt ?? ts,
    updatedAt: o.updatedAt ?? ts,
    lastMaintenanceAt: o.lastMaintenanceAt ?? '',
    lastDecayDate: o.lastDecayDate ?? '',
    meta: {
      inboxSeen: o.inboxSeen ?? [],
      sourceSeen: o.sourceSeen ?? [],
      firstOwnerRecordId: o.firstOwnerRecordId ?? '',
      firstOwnerAt: o.firstOwnerAt ?? '',
      firstMetSource: o.firstMetSource ?? '',
      firstMetAt: o.firstMetAt ?? '',
      firstMetRecordIds: o.firstMetRecordIds ?? [],
      firstMetEventId: o.firstMetEventId ?? '',
    },
    alerts: o.alerts ?? { level: 0, at: null, acknowledgedLevel: 0, acknowledgedAt: null, lastNotified: {} },
    stats: o.stats ?? { ingested: 0, fromBili: 0, fromQq: 0, decayed: 0, compacted: 0, forgotten: 0, lastIngestAt: null, lastDecayAt: null, lastCompactionAt: null },
    records: o.records ?? [],
  };
}

export function genCases({ add, NOW }) {
  const ago = (ms) => new Date(NOW - ms).toISOString();

  // ── config ────────────────────────────────────────────────────────────
  for (const input of [undefined, null, {}, [], 'x', 5, { maxChars: -1, recentDays: 'x', injectMaxChars: { qq: 0 }, dailyHour: 999 }, { maxChars: 5000, injectMaxChars: { qq: 900, bili: 700 }, recentDays: 3, fuzzyAfterDays: 0, forgetAfterDays: 7, dailyHour: 0, minOwnerImportance: 50, maxRecords: 100, fullMaxBytes: 0, fullMaxRecords: 5, fullMarkdownMaxBytes: 1024 }, { fullMaxBytes: 1, fullMaxRecords: 1, autoCompact: false, notifyOwner: false, includeQqInBili: true, enabled: false }, { fullMaxBytes: 999999999999, fullMaxRecords: 99999999 }]) {
    add('mc.normalizeMemoryCardConfig', { input });
  }

  // ── redactForMemory ───────────────────────────────────────────────────
  const REDACT = [
    'token=sk-abcdefghijklmnop 手机 13800138000 链接 https://example.com/a/b?c=1',
    '密码是 hunter2，key: abcdef123456',
    'authorization: bearer xyz1234567890',
    '我的身份证 110101199001011234 和银行卡 6222021234567890123',
    '访问 http://a.b/c 和 https://d.e/f）结束',
    'api_key 是 sk-test-1234',
    '普通句子 token 而已',
    'a'.repeat(700),
    '甲\x00乙\x0b丙\n\n\n丁  戊\t己',
    'QQ 10001 在群里说 mid 20003',
    '看 BV1abcdefgh 这个视频',
    '  前后空白  ',
    'ghp_1234567890abcdef 是令牌',
    'xoxoxo',
    '一'.repeat(500),
    '',
    null,
  ];
  for (const text of REDACT) {
    add('mc.redactForMemory', { text, opts: {} });
    add('mc.redactForMemory', { text, opts: { scope: 'shared' } });
    add('mc.redactForMemory', { text, opts: { scope: 'bili', maxChars: 100 } });
    add('mc.redactForMemory', { text, opts: { scope: 'qq', maxChars: 4000 } });
    add('mc.redactForMemory', { text, opts: { scope: 'qq', maxChars: 'x' } });
  }

  // ── detectEmotionScore / looksNoteworthyMessage ───────────────────────
  const EMO = ['', '好想你！', '今天有点难过，想抱抱', '谢谢你一直陪着我', '哈哈哈哈笑死', '我讨厌这样', '普通的一句话没有任何情绪', '喜欢喜欢喜欢好喜欢', '？？？', '太开心了！！！', '累', '想念和舍不得'];
  for (const text of EMO) add('mc.detectEmotionScore', { text });
  const NOTE = ['', '嗯', '在吗', '今天好累啊想抱抱你', '第一次和你说话', '说好了下次一起去', '对不起我错了和好', '主人今天怎么样', '芸汐你好呀', '这是一段很普通的陈述句，没有问题也没有请求。', '芸汐芸汐芸汐', '】'];
  for (const text of NOTE) {
    add('mc.looksNoteworthyMessage', { text, opts: {} });
    add('mc.looksNoteworthyMessage', { text, opts: { names: ['芸汐', '角色'] } });
    add('mc.looksNoteworthyMessage', { text, opts: { names: [] } });
    add('mc.looksNoteworthyMessage', { text, opts: { names: ['', null, '甲乙丙丁'] } });
  }

  // ── createEmptyCard / normalizeCard ───────────────────────────────────
  add('mc.createEmptyCard', { now: NOW });
  add('mc.createEmptyCard', { now: NOW + 12 * DAY });
  const RAW_CARDS = [
    undefined, null, {}, [], 5, { records: null },
    { createdAt: 'oops', records: [{ text: '甲的记忆' }] },
    { version: 99, records: [{ title: '只有标题' }, { text: '' }, null, 'x', { text: '  留白  ', title: ' 标题 ', platform: 'weird', scope: 5, clarity: 'nope', importance: 999, emotional: -3, createdAt: '2026-10-20T10:00:00+08:00', tags: ['a', 'b', 'a'], initialProbability: 5, initialTier: 'zzz' }] },
    { meta: { inboxSeen: ['a', null, 'b'], sourceSeen: 'not-array', firstMetRecordIds: ['x', '', 'y'], firstMetSource: 'manual', firstMetEventId: 'mem_e' }, alerts: { lastNotified: 5, level: 2 }, stats: { ingested: 3, fromPet: 7 }, records: [{ id: 'mem_e', source: 'qq-owner', text: '和主人的第一次', tags: ['owner'] }] },
    { records: [{ text: '甲', createdAt: NOW - 100 * DAY }], extra: 'kept' },
  ];
  for (const raw of RAW_CARDS) add('mc.normalizeCard', { raw, now: NOW });

  // ── initialProbabilityForOffset ───────────────────────────────────────
  for (const n of [-5, 0, 9, 10, 19, 20, 29, 30, 365]) add('mc.initialProbabilityForOffset', { n });
  for (const n of ['x', null, '12']) add('mc.initialProbabilityForOffset', { n });

  // ── refreshInitialState ───────────────────────────────────────────────
  const ownerRecs = [
    mkRec({ n: 1, id: 'm0', source: 'qq-owner', tags: ['owner'], text: '第一次和主人说话', createdAt: ago(60 * DAY), importance: 80 }),
    mkRec({ n: 2, id: 'm5', source: 'qq-owner', tags: ['owner'], text: '和主人聊了喜欢的东西', createdAt: ago(55 * DAY) }),
    mkRec({ n: 3, id: 'm15', source: 'qq-owner', tags: ['owner'], text: '主人说今天有点累', createdAt: ago(45 * DAY) }),
    mkRec({ n: 4, id: 'm40', source: 'qq-owner', tags: ['owner'], text: '很久以后又一次聊天', createdAt: ago(20 * DAY) }),
    mkRec({ n: 5, id: 'mb', source: 'bili-video', platform: 'bili', scope: 'bili', text: '在 B 站看了一个视频', createdAt: ago(2 * DAY) }),
  ];
  add('mc.refreshInitialState', { card: mkCard({ records: ownerRecs, firstOwnerAt: ago(60 * DAY) }, NOW) });
  add('mc.refreshInitialState', { card: mkCard({ records: ownerRecs }, NOW) });
  add('mc.refreshInitialState', { card: mkCard({ records: [] }, NOW) });
  add('mc.refreshInitialState', { card: mkCard({ records: [mkRec({ n: 9, id: 'me', source: 'qq-owner', tags: ['owner', 'initial', 'first'], kind: 'firstMeet', pinned: true, firstMet: true, isInitial: true, importance: 100, text: '和主人的初次相遇' })], firstMetSource: 'manual', firstMetEventId: 'me', firstMetRecordIds: ['me'] }, NOW) });
  add('mc.refreshInitialState', { card: mkCard({ records: [mkRec({ n: 10, id: 'me2', source: 'manual', sourceId: 'first-meet:abc', tags: ['owner', 'first'], text: '合并的初次相遇' })], firstMetSource: 'manual', firstMetEventId: 'me2', firstMetRecordIds: ['me2'] }, NOW) });

  // ── designateFirstMeeting / mergeMemories / clearFirstMeeting ─────────
  const dcard = () => mkCard({ records: [mkRec({ n: 1, id: 'a', source: 'qq-owner', tags: ['owner'], text: '最早认识的那天', createdAt: ago(50 * DAY) }), mkRec({ n: 2, id: 'b', source: 'qq-owner', tags: ['owner'], text: '一起在群里聊到很晚', createdAt: ago(47 * DAY) }), mkRec({ n: 3, id: 'c', source: 'qq-owner', tags: ['owner'], text: '主人夸了我', createdAt: ago(42 * DAY) }), mkRec({ n: 4, id: 'x', source: 'qq-group', text: '群友的话' })] }, NOW);
  add('mc.designateFirstMeeting', { card: dcard(), ids: [] });
  add('mc.designateFirstMeeting', { card: dcard(), ids: ['b'], now: NOW });
  add('mc.designateFirstMeeting', { card: dcard(), ids: ['a', 'b', 'c'], now: NOW });
  add('mc.designateFirstMeeting', { card: dcard(), ids: ['a', 'a', 'b'], now: NOW });
  add('mc.designateFirstMeeting', { card: dcard(), ids: ['zz'], now: NOW });
  add('mc.designateFirstMeeting', { card: dcard(), ids: ['x'], now: NOW });
  add('mc.designateFirstMeeting', { card: dcard(), ids: ['a', 'x'], now: NOW });
  const mcard = () => mkCard({ records: [mkRec({ n: 1, id: 'o', source: 'qq-owner', tags: ['owner'], text: '最初的主人互动', createdAt: ago(40 * DAY) }), mkRec({ n: 2, id: 'b1', source: 'bili-video', platform: 'bili', scope: 'bili', tags: ['bili'], title: '鲸鱼娘', text: '在 B 站看了《鲸鱼娘》', createdAt: ago(10 * DAY) }), mkRec({ n: 3, id: 'b2', source: 'bili-video', platform: 'bili', scope: 'bili', tags: ['bili'], title: '猫猫', text: '在 B 站看了《猫猫》', createdAt: ago(9 * DAY) }), mkRec({ n: 4, id: 'q1', source: 'manual', platform: 'qq', scope: 'qq', tags: ['manual'], text: '手动记的一条 QQ 事', createdAt: ago(2 * DAY) })] }, NOW);
  add('mc.mergeMemories', { card: mcard(), ids: ['b1'], opts: { now: NOW } });
  add('mc.mergeMemories', { card: mcard(), ids: ['b1', 'b2'], opts: { title: '周末刷到的两个视频', pinned: true, now: NOW } });
  add('mc.mergeMemories', { card: mcard(), ids: ['b1', 'b2'], opts: { title: '', pinned: false, now: NOW } });
  add('mc.mergeMemories', { card: mcard(), ids: ['b1', 'b2', 'q1'], opts: { pinned: false, now: NOW } });
  add('mc.mergeMemories', { card: mcard(), ids: ['zb1', 'b2'], opts: { now: NOW } });
  add('mc.mergeMemories', { card: mcard(), ids: ['b1', 'b1'], opts: { now: NOW } });
  const fmcard = () => mkCard({ records: [mkRec({ n: 1, id: 'e', source: 'manual', sourceId: 'first-meet:xyz', tags: ['owner', 'first'], kind: 'firstMeet', pinned: true, firstMet: true, text: '和主人的初次相遇' }), mkRec({ n: 2, id: 'a', source: 'qq-owner', tags: ['owner'], text: '最早认识的那天', createdAt: ago(50 * DAY) })], firstMetSource: 'manual', firstMetEventId: 'e', firstMetRecordIds: ['e'] }, NOW);
  add('mc.mergeMemories', { card: fmcard(), ids: ['e', 'a'], opts: { now: NOW } });
  add('mc.clearFirstMeeting', { card: fmcard() });
  add('mc.clearFirstMeeting', { card: mkCard({ firstMetSource: 'auto', records: [mkRec({ n: 1, id: 'a', source: 'qq-owner', tags: ['owner'], text: '最早认识的那天' })] }, NOW) });
  add('mc.clearFirstMeeting', { card: mkCard({}, NOW) });

  // ── scoreMemory ───────────────────────────────────────────────────────
  const SCORES = [
    {},
    { text: '主人第一次对wo说：以后就是一家人了，最喜欢角色', isOwner: true, isPrivate: true, direct: true, isFirst: true },
    { text: '主人说今天有点难过，想抱抱角色', isOwner: true, isPrivate: true, direct: true },
    { text: '主人：在吗，帮我看看这个报错', isOwner: true, isPrivate: true, direct: true },
    { text: '哈哈哈这个视频好好笑' },
    { text: '短' },
    { text: '说好了下次一起去', source: 'qq-group', tags: ['x'] },
    { text: '对不起我错了', source: 'qq-private' },
    { text: '我喜欢吃拉面', source: 'system' },
    { text: '在 B 站看了鲸鱼娘', source: 'bili-video', score: 14, favorite: true, anecdote: true },
    { text: '普通的B站记录', source: 'bili-dynamic', score: 30 },
    { text: '手动记的一条', source: 'manual', manualImportance: 77 },
    { text: '有情绪的话', pinned: true, scope: 'bili', platform: 'pet' },
    { text: '短句', manualImportance: 'abc' },
    { text: '一次很长的陈述句内容很多很多很多很多' },
  ];
  for (const input of SCORES) {
    add('mc.scoreMemory', { input, config: {} });
    add('mc.scoreMemory', { input, config: { maxChars: 4000 } });
  }

  // ── addMemoryRecord / addManualMemory ─────────────────────────────────
  const baseRecords = [mkRec({ n: 1, id: 'r1', source: 'qq-owner', tags: ['owner'], text: '主人说今天想你了', sourceId: 's1', createdAt: ago(1 * DAY) })];
  const ADD = [
    { text: '新的一条群消息，内容还挺长', source: 'qq-group', speaker: '甲' },
    { text: '主人又说话了', source: 'qq-owner', isOwner: true, isPrivate: true, direct: true },
    { text: '主人说今天想你了', source: 'qq-owner', sourceId: 's1', isOwner: true },
    { text: '和之前一样的文本', source: 'qq-group', speaker: '甲', createdAt: ago(1000) },
    { text: '' },
    { title: '只有标题的', text: '' },
    { text: 'token=sk-abcdefghijklmnop 要脱敏', source: 'qq-group' },
    { text: 'B站看到的关于大选新闻的内容', source: 'bili-video', scope: 'bili', platform: 'bili', score: 3 },
  ];
  for (const input of ADD) {
    add('mc.addMemoryRecord', { card: mkCard({ records: baseRecords }, NOW), input, config: {}, now: NOW });
    add('mc.addMemoryRecord', { card: mkCard({ records: baseRecords }, NOW), input, config: { maxRecords: 100 } , now: NOW });
  }
  add('mc.addManualMemory', { card: mkCard({ records: [] }, NOW), payload: { text: '手动记下的一件事' }, config: {}, now: NOW });
  add('mc.addManualMemory', { card: mkCard({ records: [] }, NOW), payload: { text: '一条B站手记', scope: 'bili', title: '标题', importance: 88, tags: ['a'] }, config: {}, now: NOW });
  add('mc.addManualMemory', { card: mkCard({ records: [] }, NOW), payload: { text: '共享的手记', scope: 'shared', importance: 'x' }, config: {}, now: NOW });
  add('mc.addManualMemory', { card: mkCard({ records: [] }, NOW), payload: { text: '' }, config: {}, now: NOW });

  // ── touchMemories ─────────────────────────────────────────────────────
  const touchCard = () => mkCard({ records: [
    mkRec({ n: 1, id: 't1', source: 'qq-owner', tags: ['owner'], title: '和主人聊周末', text: '周末去看电影吧' }),
    mkRec({ n: 2, id: 't2', source: 'qq-group', title: '甲的消息', text: '今天天气不错' }),
    mkRec({ n: 3, id: 't3', source: 'bili-video', platform: 'bili', scope: 'bili', title: '鲸鱼娘', text: '在 B 站看了鲸鱼娘' }),
  ] }, NOW);
  for (const text of ['周末去看电影吧', '鲸鱼娘很好看', '天气', '短', '', '今天天气不错', '周末电影']) {
    add('mc.touchMemories', { card: touchCard(), text, now: NOW });
  }

  // ── ingestInboxLines ──────────────────────────────────────────────────
  const inboxLines = (items) => items.map((i) => JSON.stringify(i));
  const INBOX = [
    [{}],
    [{ at: ago(60_000), kind: 'private', sender: '主人', senderId: '10001', text: '角色，今天过得怎么样呀', isOwner: true, private: true, direct: true }],
    [{ at: ago(120_000), kind: 'group', sender: '甲', senderId: '10002', text: '芸汐在吗', direct: true }],
    [{ at: ago(120_000), kind: 'group', sender: '甲', senderId: '10002', text: '/command' }],
    [{ at: ago(120_000), kind: 'group', sender: '甲', senderId: '10002', text: '[图片] 看图' }],
    [{ at: ago(120_000), kind: 'private', sender: '主人', senderId: '10001', text: '今天有点想你了', isOwner: true, private: true, direct: true, conversationKey: 'private:10001' }, { at: ago(60_000), kind: 'private', sender: '角色', senderId: '2', text: 'wo也想你，抱抱', isSelf: true, private: true, conversationKey: 'private:10001' }, { at: ago(30_000), kind: 'private', sender: '角色', senderId: '2', text: '这个视频好可爱呀', isSelf: true, private: false, conversationKey: 'group:9' }],
    [{ at: ago(120_000), platform: 'pet', kind: 'private', sender: '主人', isOwner: true, private: true, direct: true, conversationKey: 'pet', text: '今天桌面上陪我一会儿好不好呀' }, { at: ago(90_000), platform: 'pet', kind: 'private', sender: '小咪', isSelf: true, private: true, conversationKey: 'pet', text: 'hao呀，wo就在桌面上陪你 mer' }, { at: ago(10_000), platform: 'pet', kind: 'private', sender: '小咪', isSelf: true, private: true, conversationKey: 'pet', text: '咪…突然想跟你说句话' }],
    ['not json', '{}', '[]', '"str"'],
    [{ at: 'not-a-date', kind: 'group', sender: '乙', senderId: '10003', text: '这条时间是坏的', direct: true }],
    [{ at: ago(5000), kind: 'group', sender: '乙', senderId: '10003', text: '一条普通群消息', isOwner: false, direct: true }],
  ];
  for (const lines of INBOX) {
    add('mc.ingestInboxLines', { card: mkCard({}, NOW), lines: inboxLines(lines), config: {}, now: NOW });
  }
  add('mc.ingestInboxLines', { card: mkCard({ inboxSeen: [/* none */] }, NOW), lines: inboxLines([{ at: ago(60_000), kind: 'group', sender: '乙', senderId: '10003', text: '重复的一条消息', direct: true }]), config: {}, now: NOW });

  // ── ingestBiliEntries ─────────────────────────────────────────────────
  const BILI = [
    [],
    [null, 'x', {}],
    [{ id: 'bv:BV1aaa', type: 'video', title: '鲸鱼娘学黑话', text: '有趣', reason: 'AI 运营号自己学黑话，诚实又好笑', score: 14, favorite: false, at: ago(1 * DAY) }],
    [{ id: 'bv:BV1bbb', type: 'dynamic', title: '午mer', text: '今天看到一条很好笑的二创', score: 12, favorite: true, at: ago(2 * DAY) }],
    [{ id: 'bv:BV1ccc', type: 'video', title: '某国大选新闻', text: '时政', reason: '新闻', score: 3, at: ago(3 * DAY) }],
    [{ id: 'bv:BV1ddd', type: 'comment', title: '评论', note: '这条评论很好笑', at: now0(2 * DAY) }],
    [{ id: 'bv:BV1eee', type: 'video', title: '《已经带书名号》', anecdote: '日记里写过', score: 5, at: ago(4 * DAY) }],
    [{ id: 'bv:BV1fff', type: 'video' }, { id: '', type: 'video', title: 'x' }, { id: 'bv:dup', type: 'video', title: '重复', at: ago(1 * DAY) }, { id: 'bv:dup', type: 'video', title: '重复2', at: ago(1 * DAY) }],
    [{ id: 'bv:BV1ggg', type: 'video', title: '', text: '' }],
  ];
  function now0(ms) { return new Date(NOW - ms).toISOString(); }
  for (const entries of BILI) {
    add('mc.ingestBiliEntries', { card: mkCard({}, NOW), entries, config: {}, now: NOW });
  }

  // ── targetClarity ─────────────────────────────────────────────────────
  const CLARITY = [
    { pinned: true, importance: 1 },
    { pinned: false, importance: 5 },
    { pinned: false, importance: 20, createdAt: ago(1 * DAY), lastSeenAt: ago(1 * DAY) },
    { pinned: false, importance: 40, createdAt: ago(10 * DAY), lastSeenAt: ago(10 * DAY) },
    { pinned: false, importance: 80, createdAt: ago(10 * DAY), lastSeenAt: ago(10 * DAY) },
    { pinned: false, importance: 10, createdAt: ago(80 * DAY), lastSeenAt: ago(80 * DAY) },
    { pinned: false, importance: 5, createdAt: ago(200 * DAY), lastSeenAt: ago(200 * DAY), tags: ['owner'], isInitial: false },
    { pinned: false, importance: 5, createdAt: ago(200 * DAY), lastSeenAt: ago(200 * DAY), isInitial: true },
    { pinned: false, importance: 70, createdAt: ago(30 * DAY), lastSeenAt: ago(30 * DAY), tags: ['owner'] },
    { pinned: false, importance: 30, createdAt: ago(30 * DAY), lastSeenAt: ago(30 * DAY), recallCount: 6 },
    { pinned: false, importance: 30, createdAt: ago(50 * DAY), lastSeenAt: ago(1 * DAY) },
    { pinned: false, importance: 65, createdAt: ago(100 * DAY), lastSeenAt: ago(100 * DAY) },
  ];
  for (const r of CLARITY) {
    add('mc.targetClarity', { record: mkRec({ ...r, createdAt: r.createdAt ?? ago(200 * DAY), lastSeenAt: r.lastSeenAt ?? ago(200 * DAY) }), config: {}, now: NOW });
    add('mc.targetClarity', { record: mkRec({ ...r, createdAt: r.createdAt ?? ago(200 * DAY), lastSeenAt: r.lastSeenAt ?? ago(200 * DAY) }), config: { recentDays: 3, fuzzyAfterDays: 0, forgetAfterDays: 30, minOwnerImportance: 50 }, now: NOW });
  }

  // ── applyDailyDecay ───────────────────────────────────────────────────
  const decayCard = () => mkCard({ records: [
    mkRec({ n: 1, id: 'd1', source: 'bili-video', platform: 'bili', scope: 'bili', text: '一条不太重要的旧视频记录', importance: 5, clarity: 'clear', createdAt: ago(20 * DAY), lastSeenAt: ago(20 * DAY) }),
    mkRec({ n: 2, id: 'd2', source: 'qq-owner', tags: ['owner'], text: '主人重要的话，抱抱', importance: 90, clarity: 'vivid', createdAt: ago(80 * DAY), lastSeenAt: ago(80 * DAY) }),
    mkRec({ n: 3, id: 'd3', source: 'qq-owner', tags: ['owner'], pinned: true, anchor: true, text: '最早的一句话', importance: 100, clarity: 'vivid', createdAt: ago(100 * DAY), lastSeenAt: ago(100 * DAY) }),
    mkRec({ n: 4, id: 'd4', source: 'qq-group', text: '最近的一条群消息', importance: 30, clarity: 'fuzzy', createdAt: ago(1 * DAY), lastSeenAt: ago(1 * DAY) }),
    mkRec({ n: 5, id: 'd5', source: 'qq-group', text: '已经模糊的旧事', importance: 10, clarity: 'trace', createdAt: ago(120 * DAY), lastSeenAt: ago(120 * DAY) }),
  ] }, NOW);
  add('mc.applyDailyDecay', { card: decayCard(), config: {}, now: NOW, force: true, steps: 1 });
  add('mc.applyDailyDecay', { card: decayCard(), config: {}, now: NOW, force: true, steps: 4 });
  add('mc.applyDailyDecay', { card: decayCard(), config: {}, now: NOW, force: false, steps: 1 });
  add('mc.applyDailyDecay', { card: mkCard({ records: decayCard().records, lastDecayDate: '2026-10-26' }, NOW), config: {}, now: NOW, force: false, steps: 1 });
  add('mc.applyDailyDecay', { card: decayCard(), config: { recentDays: 3, forgetAfterDays: 7 }, now: NOW, force: true, steps: 10 });

  // ── decayDaysBetween / needsDailyDecay ────────────────────────────────
  for (const from of ['2026-10-26', '2026-10-20', '', null, 'garbage']) add('mc.decayDaysBetween', { fromDate: from, now: NOW });
  add('mc.decayDaysBetween', { fromDate: '2026-09-01', now: NOW });
  add('mc.needsDailyDecay', { card: mkCard({ lastDecayDate: '' }, NOW), config: {}, now: NOW });
  add('mc.needsDailyDecay', { card: mkCard({ lastDecayDate: '2026-10-26' }, NOW), config: {}, now: NOW });
  add('mc.needsDailyDecay', { card: mkCard({ lastDecayDate: '' }, NOW), config: { dailyHour: 23 }, now: NOW });
  add('mc.needsDailyDecay', { card: mkCard({ lastDecayDate: '' }, NOW), config: { dailyHour: 0 }, now: NOW });
  add('mc.needsDailyDecay', { card: mkCard({ lastDecayDate: '' }, NOW), config: {}, now: NOW - 20 * 60 * 60 * 1000 });

  // ── compactMemoryCard ─────────────────────────────────────────────────
  const compactCard = () => {
    const recs = [];
    for (let i = 0; i < 40; i += 1) {
      recs.push(mkRec({ n: 100 + i, id: `c${i}`, source: 'bili-video', platform: 'bili', scope: 'bili', tags: ['bili'], text: `第 ${i} 个普通视频，记录一点没什么重要的内容，只是为了把容量撑大一点。`, title: `普通视频 ${i}`, importance: 5 + (i % 7), clarity: i % 2 ? 'fuzzy' : 'clear', createdAt: ago((i + 1) * DAY), lastSeenAt: ago((i + 1) * DAY) }));
    }
    recs.push(mkRec({ n: 2, id: 'owner1', source: 'qq-owner', tags: ['owner'], text: '主人说最喜欢角色了，抱抱', importance: 90, clarity: 'vivid', createdAt: ago(30 * DAY), lastSeenAt: ago(30 * DAY) }));
    recs.push(mkRec({ n: 3, id: 'anchor1', source: 'qq-owner', tags: ['owner'], pinned: true, anchor: true, text: '最早和主人说话，这件事永远记得', importance: 100, clarity: 'vivid', createdAt: ago(100 * DAY), lastSeenAt: ago(100 * DAY) }));
    return mkCard({ records: recs }, NOW);
  };
  add('mc.compactMemoryCard', { card: compactCard(), config: { maxChars: 3000 }, opts: { targetRatio: 0.8, now: NOW } });
  add('mc.compactMemoryCard', { card: compactCard(), config: { maxChars: 3000 }, opts: { targetRatio: 0.95, now: NOW } });
  add('mc.compactMemoryCard', { card: mkCard({}, NOW), config: { maxChars: 3000 }, opts: { now: NOW } });
  add('mc.compactMemoryCard', { card: compactCard(), config: { maxChars: 0, warnChars: 2000 }, opts: { targetRatio: 0.3, now: NOW } });

  // ── renderMemoryCard / memoryCardStatus ───────────────────────────────
  const renderCard = () => mkCard({ records: [
    mkRec({ n: 1, id: 'p1', source: 'qq-owner', tags: ['owner'], text: '主人说今天有点难过，想抱抱', importance: 90, clarity: 'vivid', createdAt: ago(2 * DAY), lastSeenAt: ago(1 * DAY), speaker: '主人' }),
    mkRec({ n: 2, id: 'f1', source: 'manual', sourceId: 'first-meet:x', tags: ['owner', 'first'], kind: 'firstMeet', pinned: true, firstMet: true, isInitial: true, initialTier: 'first-meet', initialProbability: 1, text: '和主人的初次相遇', importance: 100, clarity: 'vivid', createdAt: ago(60 * DAY), lastSeenAt: ago(60 * DAY), speaker: '主人' }),
    mkRec({ n: 3, id: 'i1', source: 'qq-owner', tags: ['owner', 'initial'], isInitial: true, initialTier: 'first10', initialProbability: 0.9, text: '最初那几天常聊天', importance: 40, clarity: 'clear', createdAt: ago(55 * DAY), lastSeenAt: ago(55 * DAY), speaker: '主人' }),
    mkRec({ n: 4, id: 'r1', source: 'qq-group', text: '最近群里说的话', importance: 30, clarity: 'clear', createdAt: ago(1 * DAY), lastSeenAt: ago(1 * DAY), speaker: '甲', private: false }),
    mkRec({ n: 5, id: 'b1', source: 'bili-video', platform: 'bili', scope: 'bili', tags: ['bili'], title: '鲸鱼娘', text: '在 B 站看了《鲸鱼娘》', importance: 25, clarity: 'clear', createdAt: ago(3 * DAY), lastSeenAt: ago(3 * DAY) }),
    mkRec({ n: 6, id: 'z1', source: 'qq-group', text: '已经模糊的旧事', importance: 15, clarity: 'fuzzy', createdAt: ago(50 * DAY), lastSeenAt: ago(50 * DAY) }),
    mkRec({ n: 7, id: 'z2', source: 'qq-group', text: '只剩印象的旧事', importance: 8, clarity: 'trace', createdAt: ago(70 * DAY), lastSeenAt: ago(70 * DAY) }),
    mkRec({ n: 8, id: 'pe1', source: 'pet-owner', platform: 'pet', scope: 'pet', tags: ['pet', 'owner'], text: '桌宠里和主人说的话', importance: 60, clarity: 'vivid', createdAt: ago(1 * DAY), lastSeenAt: ago(1 * DAY), speaker: '主人', private: true }),
    mkRec({ n: 9, id: 'se1', source: 'qq-self', text: '她自己说的一句话', isSelf: true, speaker: '角色', importance: 35, clarity: 'clear', createdAt: ago(1 * DAY), lastSeenAt: ago(1 * DAY), botReply: '' }),
    mkRec({ n: 10, id: 'se2', source: 'qq-owner', tags: ['owner'], text: '主人问她今天怎么样', botReply: '今天很好呀，抱抱你', importance: 70, clarity: 'vivid', createdAt: ago(1 * DAY), lastSeenAt: ago(1 * DAY), speaker: '主人', private: true }),
    mkRec({ n: 11, id: 'sens1', source: 'qq-group', text: '关于某国大选的敏感内容', importance: 20, clarity: 'clear', sensitive: true, createdAt: ago(2 * DAY), lastSeenAt: ago(2 * DAY), speaker: '乙' }),
  ] }, NOW);
  for (const full of [true, false]) {
    for (const platform of ['all', 'qq', 'bili']) {
      add('mc.renderMemoryCard', { card: renderCard(), config: { maxChars: 4000, injectMaxChars: { qq: 900, bili: 700 } }, full, platform, maxChars: full ? undefined : 900, now: NOW });
    }
  }
  add('mc.renderMemoryCard', { card: mkCard({}, NOW), config: {}, full: true, now: NOW });
  add('mc.renderMemoryCard', { card: mkCard({}, NOW), config: {}, full: false, platform: 'qq', maxChars: 900, now: NOW });
  add('mc.renderMemoryCard', { card: renderCard(), config: { maxChars: 0, warnChars: 2000 }, full: true, now: NOW });
  add('mc.renderMemoryCard', { card: renderCard(), config: { maxChars: 0, warnChars: 0 }, full: false, platform: 'qq', maxChars: 100, now: NOW });
  add('mc.renderMemoryCard', { card: renderCard(), config: { includeQqInBili: true }, full: false, platform: 'bili', maxChars: 700, now: NOW });
  add('mc.renderMemoryCard', { card: renderCard(), config: {}, full: false, platform: 'weird', maxChars: 2000, now: NOW });
  for (const cfg of [{ maxChars: 3000 }, { maxChars: 0, warnChars: 2000 }, { maxChars: 60000, warnChars: 30000 }, { maxChars: 0, warnChars: 0 }]) {
    add('mc.memoryCardStatus', { card: renderCard(), config: cfg, now: NOW });
  }
  add('mc.memoryCardStatus', { card: mkCard({}, NOW), config: { maxChars: 0, warnChars: 2000 }, now: NOW });

  // ── renderFullMemoryCard ──────────────────────────────────────────────
  const FULLRECS = [mkRec({ n: 1, id: 'fr1', source: 'qq-owner', tags: ['owner'], firstMet: true, isInitial: true, text: '初次相遇的记录', importance: 100, clarity: 'vivid', createdAt: ago(60 * DAY) }), mkRec({ n: 2, id: 'fr2', source: 'qq-owner', tags: ['owner'], isInitial: true, text: '最初的日子', importance: 50, createdAt: ago(55 * DAY) }), mkRec({ n: 3, id: 'fr3', source: 'bili-video', platform: 'bili', scope: 'bili', tags: ['bili'], text: 'B站的一条', importance: 20, createdAt: ago(3 * DAY) }), mkRec({ n: 4, id: 'fr4', source: 'qq-group', speaker: '甲', text: '群里的记忆', botReply: '她回了一句', importance: 30, createdAt: ago(2 * DAY) })];
  add('mc.renderFullMemoryCard', { records: FULLRECS, truncated: false, now: NOW });
  add('mc.renderFullMemoryCard', { records: FULLRECS, truncated: true, now: NOW });
  add('mc.renderFullMemoryCard', { records: [], truncated: false, now: NOW });
  add('mc.renderFullMemoryCard', { records: null, truncated: false, now: NOW });

  // ── notify ────────────────────────────────────────────────────────────
  add('mc.shouldNotifyOwner', { card: mkCard({}, NOW), level: 1, now: NOW });
  add('mc.shouldNotifyOwner', { card: mkCard({ alerts: { level: 1, at: null, acknowledgedLevel: 0, acknowledgedAt: null, lastNotified: { 1: NOW - 60_000 } } }, NOW), level: 1, now: NOW });
  add('mc.shouldNotifyOwner', { card: mkCard({ alerts: { level: 2, at: null, acknowledgedLevel: 0, acknowledgedAt: null, lastNotified: { 2: NOW - 13 * 60 * 60 * 1000 } } }, NOW), level: 2, now: NOW });
  add('mc.shouldNotifyOwner', { card: mkCard({}, NOW), level: 0, now: NOW });
  add('mc.shouldNotifyOwner', { card: mkCard({ alerts: {} }, NOW), level: 3, now: NOW, cooldownMs: 1000 });
  add('mc.markOwnerNotified', { card: mkCard({}, NOW), level: 1, now: NOW });
  add('mc.markOwnerNotified', { card: mkCard({ alerts: { level: 2, at: null, acknowledgedLevel: 0, acknowledgedAt: null, lastNotified: {} } }, NOW), level: 2, now: NOW });

  // ── misc ──────────────────────────────────────────────────────────────
  add('mc.createEmptyFullStats', { now: NOW });
  add('mc.resolveMemoryCardPaths', { dir: '/tmp/memory' });
  add('mc.resolveMemoryCardPaths', { dir: null });
}

export async function handlers({ src }) {
  const mc = await import(src('memory-card.js'));
  const clone = (v) => structuredClone(v);
  const nowOf = (c) => c.now;
  return {
    'mc.normalizeMemoryCardConfig': (a) => mc.normalizeMemoryCardConfig(a.input),
    'mc.redactForMemory': (a) => mc.redactForMemory(a.text, a.opts === undefined ? undefined : a.opts),
    'mc.detectEmotionScore': (a) => mc.detectEmotionScore(a.text),
    'mc.looksNoteworthyMessage': (a) => mc.looksNoteworthyMessage(a.text, a.opts === undefined ? undefined : a.opts),
    'mc.createEmptyCard': (a) => mc.createEmptyCard(a.now),
    'mc.normalizeCard': (a) => mc.normalizeCard(a.raw),
    'mc.initialProbabilityForOffset': (a) => mc.initialProbabilityForOffset(a.n),
    'mc.refreshInitialState': (a) => {
      const card = clone(a.card);
      mc.refreshInitialState(card);
      return card;
    },
    'mc.designateFirstMeeting': (a, c) => {
      const card = clone(a.card);
      const result = mc.designateFirstMeeting(card, a.ids, { now: nowOf(c) });
      return { result, card };
    },
    'mc.mergeMemories': (a, c) => {
      const card = clone(a.card);
      const o = a.opts ?? {};
      const result = mc.mergeMemories(card, a.ids, { title: o.title, pinned: o.pinned, now: nowOf(c) });
      return { result, card };
    },
    'mc.clearFirstMeeting': (a) => {
      const card = clone(a.card);
      const result = mc.clearFirstMeeting(card);
      return { result, card };
    },
    'mc.scoreMemory': (a) => mc.scoreMemory(a.input ?? {}, a.config ?? {}),
    'mc.addMemoryRecord': (a, c) => {
      const card = clone(a.card);
      const result = mc.addMemoryRecord(card, a.input, a.config ?? {}, nowOf(c));
      return { result, card };
    },
    'mc.addManualMemory': (a, c) => {
      const card = clone(a.card);
      const result = mc.addManualMemory(card, a.payload, a.config ?? {}, nowOf(c));
      return { result, card };
    },
    'mc.touchMemories': (a, c) => {
      const card = clone(a.card);
      const count = mc.touchMemories(card, a.text, nowOf(c));
      return { count, card };
    },
    'mc.ingestInboxLines': (a, c) => {
      const card = clone(a.card);
      const result = mc.ingestInboxLines(card, a.lines, a.config ?? {}, nowOf(c));
      return { result, card };
    },
    'mc.ingestBiliEntries': (a, c) => {
      const card = clone(a.card);
      const result = mc.ingestBiliEntries(card, a.entries, a.config ?? {}, nowOf(c));
      return { result, card };
    },
    'mc.targetClarity': (a, c) => mc.targetClarity(a.record, a.config ?? {}, nowOf(c)),
    'mc.applyDailyDecay': (a, c) => {
      const card = clone(a.card);
      const changed = mc.applyDailyDecay(card, a.config ?? {}, nowOf(c), { force: !!a.force, steps: a.steps ?? 1 });
      return { changed, card };
    },
    'mc.decayDaysBetween': (a, c) => mc.decayDaysBetween(a.fromDate, nowOf(c)),
    'mc.needsDailyDecay': (a, c) => mc.needsDailyDecay(a.card, a.config ?? {}, nowOf(c)),
    'mc.compactMemoryCard': (a, c) => {
      const card = clone(a.card);
      const o = a.opts ?? {};
      const steps = mc.compactMemoryCard(card, a.config ?? {}, { targetRatio: o.targetRatio ?? 0.85, now: nowOf(c) });
      return { steps, card };
    },
    'mc.renderMemoryCard': (a, c) => mc.renderMemoryCard(a.card, { config: a.config ?? {}, full: a.full, platform: a.platform, maxChars: a.maxChars, now: nowOf(c) }),
    'mc.memoryCardStatus': (a, c) => mc.memoryCardStatus(a.card, a.config ?? {}, nowOf(c)),
    'mc.renderFullMemoryCard': (a, c) => mc.renderFullMemoryCard(a.records, { now: nowOf(c), truncated: !!a.truncated }),
    'mc.shouldNotifyOwner': (a, c) => mc.shouldNotifyOwner(a.card, a.level, nowOf(c), a.cooldownMs),
    'mc.markOwnerNotified': (a, c) => {
      const card = clone(a.card);
      mc.markOwnerNotified(card, a.level, nowOf(c));
      return card;
    },
    'mc.createEmptyFullStats': (a) => mc.createEmptyFullStats(a.now),
    'mc.resolveMemoryCardPaths': (a) => mc.resolveMemoryCardPaths(a.dir),
  };
}
