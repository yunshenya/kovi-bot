// 作息：到点就下线，早上再上。
//
// 之前只有"游戏里的床"（夜里睡一觉继续玩），没有现实作息——凌晨两点她还在挖矿。
// 这里按服务器本地时间判定，到点直接退出游戏，免得一台机器通宵跑。

export const DEFAULT_START = 23
export const DEFAULT_END = 7

/** 解析 "23" / "7" 之类的环境变量，越界或非法就退回默认值。 */
export function parseHour(raw, fallback) {
  const value = Number(raw)
  if (!Number.isFinite(value)) return fallback
  const hour = Math.trunc(value)
  if (hour < 0 || hour > 23) return fallback
  return hour
}

/**
 * 现在是不是该睡了。
 * 支持跨零点（23 点睡、7 点起），也支持同一小时里的极短窗口。
 * @param {object} p
 * @param {Date|number} p.now        本地时间（Date 或毫秒时间戳）
 * @param {number} p.startHour      几点睡（0–23）
 * @param {number} p.endHour        几点起（0–23）
 */
export function inBedtime({ now, startHour = DEFAULT_START, endHour = DEFAULT_END }) {
  const date = now instanceof Date ? now : new Date(Number(now) || Date.now())
  const hour = date.getHours()
  if (startHour === endHour) return false
  if (startHour < endHour) return hour >= startHour && hour < endHour
  // 跨零点：23–24 与 0–7
  return hour >= startHour || hour < endHour
}

/** 还要睡多久（毫秒）；不在睡点返回 0。 */
export function msUntilWake({ now, startHour = DEFAULT_START, endHour = DEFAULT_END }) {
  const date = now instanceof Date ? now : new Date(Number(now) || Date.now())
  if (!inBedtime({ now: date, startHour, endHour })) return 0
  const wake = new Date(date.getTime())
  wake.setHours(endHour, 0, 0, 0)
  if (wake.getTime() <= date.getTime()) wake.setDate(wake.getDate() + 1)
  return wake.getTime() - date.getTime()
}
