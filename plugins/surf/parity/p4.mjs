// SPDX-License-Identifier: GPL-3.0-only
// P4 parity fixtures: sticker semantics + memory-card record fold.
//
//   SURFCORE_DIR=/tmp/surfcore node parity/p4.mjs
//
// Writes tests/fixtures/p4-expected.json. Names and ids are synthetic.
import fs from 'node:fs';
import path from 'node:path';
import { execSync } from 'node:child_process';
import { fileURLToPath, pathToFileURL } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const FIX = path.join(HERE, '..', 'tests', 'fixtures');
const SURF = path.resolve(process.env.SURFCORE_DIR || '/tmp/surfcore');
const head = execSync('git rev-parse --short HEAD', { cwd: SURF }).toString().trim();
if (!head.startsWith('59ec306')) throw new Error(`surfcore HEAD ${head} != 59ec306`);

const sem = await import(pathToFileURL(path.join(SURF, 'src', 'sticker-semantics.js')).href);
const lib = await import(pathToFileURL(path.join(SURF, 'src', 'sticker-lib.js')).href);
const card = await import(pathToFileURL(path.join(SURF, 'src', 'memory-card.js')).href);

const FIXTURE = [
  { id: 'st-1', md5: 'AA6B', desc: '咪兔 me too', emotion: 'agree', emotionAlt: ['cute'], content: '猫和兔子贴在一起说 me too，软软地附和', keywords: ['me too', '附和', '贴贴'], createdAt: '2026-10-22T01:01:02.241Z' },
  { id: 'st-2', md5: '336E', desc: '无辜被抓包', emotion: 'surprise', emotionAlt: ['wronged'], content: '动漫女孩突然被抓包，一脸心虚又无辜', keywords: ['被抓包', '心虚'], createdAt: '2026-10-22T22:06:39.465Z' },
  { id: 'st-3', md5: '4727', desc: '杂鱼♡（小咪自己）', emotion: 'tease', emotionAlt: ['smug', 'cute'], content: '蓝发女仆半眯眼笑着喊杂鱼♡，欠揍又带点撒娇', keywords: ['杂鱼', '就这', '嘲讽'], createdAt: '2026-10-22T22:06:40.000Z' },
  { id: 'st-4', md5: '7CB9', desc: '办公室顶锅吃白饭（小咪自己）', emotion: 'tired', emotionAlt: ['hungry', 'speechless'], content: '顶着锅在办公室大口扒白饭，鼓着脸摆烂', keywords: ['顶锅', '干饭', '上班'], createdAt: '2026-10-22T22:06:41.000Z' },
  { id: 'st-5', md5: 'E2A6', desc: '小咪自己·抱着碗委屈', emotion: 'wronged', emotionAlt: ['hungry', 'sad'], content: '抱着空碗眼泪汪汪，委屈巴巴地要饭', keywords: ['委屈', '要饭', '饿了'], createdAt: '2026-10-22T22:06:42.000Z' },
  { id: 'st-6', md5: '4112', desc: '委屈鲸鱼娘·花token想的', emotion: 'wronged', emotionAlt: ['sad'], content: '哭着求你们别再嘲笑我的回复，这些是我花好多 token 想的', keywords: ['别嘲笑', 'token', '破防'], createdAt: '2026-10-22T22:06:43.000Z' },
  { id: 'st-7', md5: 'A27C', desc: '雪地抱着雪球的小咪', emotion: 'cute', emotionAlt: ['happy'], content: '雪地里抱着大雪球，脸红扑扑的软萌', keywords: ['雪球', '软萌'], createdAt: '2026-10-22T22:06:44.000Z' },
  { id: 'st-8', md5: '0DC1', desc: '被摸头的摸鱼小咪', emotion: 'happy', emotionAlt: ['cute', 'tired'], content: '被摸头舒服得眯眼笑，旁边写着摸鱼', keywords: ['摸头', '摸鱼'], createdAt: '2026-10-22T22:06:45.000Z' },
];

sem.clearStickerVectorCache();
const indexed = sem.ensureStickerIndex(FIXTURE.map((e) => ({ ...e }))).entries;
const texts = ['抱着碗委屈巴巴', '求求你们别再嘲笑我的回复了', '杂鱼就这？', '今天几号了', '被摸头好舒服'];
const encodes = Object.fromEntries(texts.map((t) => [t, Array.from(sem.encodeText(t))]));
const ranks = {};
for (const t of ['求求你们别再嘲笑我的回复了', '杂鱼就这？', '被摸头好舒服', '今天几号了', '饿了想吃宵夜']) {
  ranks[t] = sem.rankStickers(indexed, t, { now: 1_793_000_000_000, topK: 2 });
}
const hint = sem.buildStickerMatchHint(ranks['求求你们别再嘲笑我的回复了'], {
  moods: sem.detectEmotions('求求你们别再嘲笑我的回复了').slice(0, 2).map((h) => h.label),
  max: 2,
});

const NOW = 1_793_000_000_000;
const records = [
  {
    id: 'mem_a', source: 'qq-owner', sourceId: 'in:1', platform: 'qq', scope: 'qq', kind: 'event',
    title: '', text: '主人甲说芸汐记得喝水', detail: '', tags: [], importance: 80,
    importanceReasons: ['owner'], emotional: 4, pinned: true, anchor: true, clarity: 'vivid',
    createdAt: new Date(NOW - 2 * 86400000).toISOString(), lastSeenAt: new Date(NOW - 2 * 86400000).toISOString(),
    decaySteps: 0, recallCount: 0, speaker: '甲', groupId: '', private: true, manual: false,
    sensitive: false, fullArchivedAt: '', botReply: '', isSelf: false, conversationKey: 'private:10001',
    initialTier: '', initialProbability: 0, isInitial: false, firstMet: true, mergedFrom: [],
  },
  {
    id: 'mem_b', source: 'qq-group', sourceId: 'in:2', platform: 'qq', scope: 'qq', kind: 'event',
    title: '', text: '乙在群里约好周末看电影', detail: '', tags: ['约定'], importance: 55,
    importanceReasons: ['plan'], emotional: 2, pinned: false, anchor: false, clarity: 'clear',
    createdAt: new Date(NOW - 86400000).toISOString(), lastSeenAt: new Date(NOW - 86400000).toISOString(),
    decaySteps: 0, recallCount: 0, speaker: '乙', groupId: '42', private: false, manual: false,
    sensitive: false, fullArchivedAt: '', botReply: '', isSelf: false, conversationKey: 'group:42',
    initialTier: '', initialProbability: 0, isInitial: false, firstMet: false, mergedFrom: [],
  },
];
const folded = card.normalizeCard({ records }, NOW);
const promptQq = card.renderMemoryCard(folded, { platform: 'qq', maxChars: 2200, now: NOW });
const promptBili = card.renderMemoryCard(folded, { platform: 'bili', maxChars: 1800, now: NOW });

const out = {
  surfcoreCommit: '59ec306',
  emotions: sem.detectEmotions('求求你们别再嘲笑我的回复了').map((h) => ({ key: h.key, score: h.score, weight: h.weight })),
  infer: {
    copula: sem.inferStickerMeta({ desc: '抱着碗的小女仆（就是 wo 自己），委屈巴巴' }),
    angry: sem.inferStickerMeta({ desc: '生气地摔笔' }),
    empty: sem.inferStickerMeta({}),
    explicit: sem.inferStickerMeta({ emotion: '开心', content: '已经写好', keywords: ['好'] }, { emotion: 'sad' }),
  },
  index: indexed.map((e) => ({ id: e.id, no: e.no, emotion: e.emotion })),
  renumber: sem.ensureStickerIndex([
    { id: 'b', createdAt: '2026-01-02T00:00:00Z' },
    { id: 'a', createdAt: '2026-01-01T00:00:00Z', no: 9 },
    { id: 'c', createdAt: '2026-01-03T00:00:00Z' },
  ]).entries.map((e) => ({ id: e.id, no: e.no })),
  encodes,
  ranks,
  hint,
  context: lib.buildStickerContext(indexed, 8),
  strategy: lib.buildStickerStrategyHint(),
  memory: {
    ids: folded.records.map((r) => r.id),
    promptQq,
    promptBili,
  },
};
fs.writeFileSync(path.join(FIX, 'p4-expected.json'), `${JSON.stringify(out)}\n`);
console.log('wrote', path.join(FIX, 'p4-expected.json'));
