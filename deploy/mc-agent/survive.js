// 保命：死太多次就先别干活了。
//
// 线上实测：15 分钟里死 4 次，auto_goal 一次没触发、plan 一次没调用——
// 不是策略不聪明，是死在原地反复送。所以这里只做两件事：
//   1. 血少就跑（阈值比"打到死"高得多）；
//   2. 短时间里连续死 → 强制"回家躲一阵"，把所有自选目标压掉。
export const FLEE_HP = 12
export const DEATH_WINDOW_MS = 5 * 60_000
export const DEATH_STREAK = 2
export const SHELTER_MS = 3 * 60_000

/** 要不要放弃手上的事、先拉开距离。 */
export function shouldFlee({ hp, distance = 99, targeted = false }) {
  if (hp <= 6) return true
  if (hp < FLEE_HP && distance <= 4) return true
  if (hp < FLEE_HP && targeted) return true
  return false
}

/** 最近一段时间死了几次。`deaths` 是时间戳数组。 */
export function recentDeaths(deaths, now, windowMs = DEATH_WINDOW_MS) {
  return (deaths || []).filter((at) => Number.isFinite(at) && now - at <= windowMs).length
}

/**
 * 死太多次就进"躲一躲"模式：返回 {shelter:true, until}，否则 {shelter:false}。
 */
export function deathStreak({ deaths, now, windowMs = DEATH_WINDOW_MS, streak = DEATH_STREAK, shelterMs = SHELTER_MS }) {
  const count = recentDeaths(deaths, now, windowMs)
  if (count >= streak) return { shelter: true, until: now + shelterMs, deaths: count }
  return { shelter: false, until: 0, deaths: count }
}

/** 回家：朝家的坐标走；已经在家附近就返回 null（让调用方决定睡还是待着）。 */
export function shelterGoal({ position, home, near = 8 }) {
  if (!position || !home) return null
  const dx = position.x - home.x
  const dz = position.z - home.z
  if (Math.hypot(dx, dz) <= near) return null
  return {
    kind: 'goto',
    x: Math.round(home.x),
    y: Math.round(home.y),
    z: Math.round(home.z),
    note: '死太多次了，先回家躲一躲',
  }
}

/** 从 env 读家坐标（没配就用 demo 基地那一片）。 */
export function homeFromEnv(env = {}) {
  const x = Number(env.MC_HOME_X)
  const y = Number(env.MC_HOME_Y)
  const z = Number(env.MC_HOME_Z)
  if ([x, y, z].every(Number.isFinite)) return { x, y, z }
  return { x: 34, y: 66, z: -288 }
}
