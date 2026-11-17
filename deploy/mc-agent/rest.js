// 歇一会儿：她不能一直玩。
//
// 现在只要没目标就每 30 秒自选一个活，凌晨两点还在挖铁矿。这里加两条约束：
//   1. 在游戏里忙够一段时间（默认 25 分钟）或做完够多的活（默认 15 个）→ 强制休息 8 分钟；
//   2. 游戏内夜里（13000–23000）如果附近有床，优先去睡而不是继续干活。
// 休息期间不派活、不推进计划，只保留对话（有人叫她照样能应）。

export const ACTIVE_MS = 25 * 60_000
export const ACTIVE_GOALS = 15
export const REST_MS = 8 * 60_000

/** 是不是游戏里的夜晚。 */
export function isNight(timeOfDay) {
  const t = Number(timeOfDay)
  return Number.isFinite(t) && t >= 13000 && t < 23000
}

/**
 * 现在这张床能不能睡。
 *
 * 原版只在夜里（12542–23460）或雷雨天接受睡觉；白天点了也没用，服务端不回
 * `sleep` 事件，而 mineflayer 只会等 3 秒然后抛 `bot is not sleeping`。
 * 线上 2026-11-17 有 19 次 sleep 失败就是这条路：明明天亮着，目标执行器还是
 * 每 2.5 秒去点一次床，白等 3 秒再记一次失败。
 *
 * 时间窗用原版常量（12542 = 日落、23460 = 日出）；`isNight` 的 13000–23000
 * 是"该去休息"的口径，两者用途不同，不要合并。
 */
export function canSleep({ timeOfDay, thunder = false } = {}) {
  if (thunder) return true
  const t = Number(timeOfDay)
  if (!Number.isFinite(t)) return false
  const tod = ((t % 24000) + 24000) % 24000
  return tod >= 12542 && tod <= 23460
}

/**
 * 该不该去休息。
 * @param {object} p
 * @param {number} p.activeSince   这轮连续干活的起点（毫秒时间戳；0 表示没在干活）
 * @param {number} p.goalsDone     这轮做了几件活
 * @param {number} p.lastRestAt    上次休息结束的时间
 * @param {number} p.now
 */
export function shouldRest({ activeSince, goalsDone = 0, lastRestAt = 0, now, activeMs = ACTIVE_MS, goals = ACTIVE_GOALS, cooldownMs = REST_MS }) {
  if (now - lastRestAt < cooldownMs) return false
  if (activeSince && now - activeSince >= activeMs) return true
  return goalsDone >= goals
}

/** 休息到什么时候（返回时间戳）。 */
export function restUntil(now, restMs = REST_MS) {
  return now + restMs
}

/** 休息时干什么：夜里且有床就睡，否则就站着歇着。 */
export function restAction({ timeOfDay, hasBed }) {
  if (isNight(timeOfDay) && hasBed) return { kind: 'sleep', note: '天黑了，睡一觉' }
  return { kind: 'idle', note: '忙了一阵，歇会儿' }
}
