// 目标做不动时，先分清为什么，再决定怎么自救。
//
// 线上 `goal_failed` 是最多的 tick 触发源（122 次里 25 次），但错误都被压成一句话，
// 于是所有失败走同一条路：再试一次 → stalled → 干等。这里把失败分成几类：
//   找不到目标 / 够不着 / 寻路超时 / 环境不满足 —— 每类给不同的自救。

export const NO_TARGET = 'no_target'
export const UNREACHABLE = 'unreachable'
export const TIMEOUT = 'timeout'
export const ENV = 'env'
export const UNKNOWN = 'unknown'

/** 从错误消息判定失败类型（sidecar 里那些错误本来就带这些词）。 */
export function classifyFailure(error) {
  const text = String(error && error.message ? error.message : error || '')
  if (/周围找过了|附近没有|没有 oak|unknown block/.test(text)) return NO_TARGET
  if (/够不着|走不到|noPath|path to goal|unreachable/.test(text)) return UNREACHABLE
  if (/timeout|超时/.test(text)) return TIMEOUT
  if (/没有床|背包里没有|附近没有床|need|不能|睡不了/.test(text)) return ENV
  return UNKNOWN
}

/**
 * 下一次该怎么办。
 * @param {object} p
 * @param {string} p.cause         classifyFailure 的结果
 * @param {number} p.failures      这个目标已经失败几次
 * @param {number} p.roams         已经换方向找了几个方向（采集专用）
 * @param {number} [p.maxFailures=3]
 * @param {number} [p.maxRoams=3]
 */
export function recoveryFor({ cause, failures = 0, roams = 0, maxFailures = 3, maxRoams = 3 }) {
  if (failures + 1 >= maxFailures) return { action: 'switch', reason: '连续失败到上限，换点别的活' }
  if (cause === NO_TARGET) {
    if (roams < maxRoams) return { action: 'roam', reason: '换个方向找找' }
    return { action: 'switch', reason: '附近确实没有，换点别的活' }
  }
  if (cause === UNREACHABLE) {
    return { action: 'retry', reason: '换下一个目标再试（不是放弃这类活）' }
  }
  if (cause === TIMEOUT) {
    return { action: 'retry', reason: '路太远/被挡，换个近点的目标' }
  }
  if (cause === ENV) {
    return { action: 'switch', reason: '环境不满足（没床/没材料），先干别的' }
  }
  return { action: 'retry', reason: '原因不明，再试一次' }
}

/** 换活：连续做不动时给她一个低风险、几乎不会失败的活。 */
export const SWITCH_DISTANCE = 16

export function switchTo({ position, seed = 0, distance = SWITCH_DISTANCE }) {
  const dirs = [
    { dx: 0, dz: -1, name: '北' },
    { dx: 1, dz: 0, name: '东' },
    { dx: 0, dz: 1, name: '南' },
    { dx: -1, dz: 0, name: '西' },
  ]
  const dir = dirs[Math.abs(Math.trunc(seed)) % dirs.length]
  const base = position || { x: 0, y: 64, z: 0 }
  return {
    kind: 'explore',
    // 16 格：实测 40 格的目标点几乎必然寻路超时（22 分钟里 50 次 timeout 就是这么来的）
    x: Math.round(base.x) + dir.dx * distance,
    y: Math.round(base.y),
    z: Math.round(base.z) + dir.dz * distance,
    distance,
    note: '这个活做不动，先' + dir.name + '边走走去看看',
  }
}
