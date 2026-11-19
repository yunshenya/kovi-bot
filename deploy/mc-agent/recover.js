// 目标做不动时，先分清为什么，再决定怎么自救。
//
// 线上 `goal_failed` 是最多的 tick 触发源（122 次里 25 次），但错误都被压成一句话，
// 于是所有失败走同一条路：再试一次 → stalled → 干等。这里把失败分成几类：
//   找不到目标 / 够不着 / 寻路超时 / 环境不满足 / 被围住 —— 每类给不同的自救。

export const NO_TARGET = 'no_target'
export const UNREACHABLE = 'unreachable'
export const TIMEOUT = 'timeout'
export const ENV = 'env'
/** 四周连头顶都是实心方块：不是"路太远"，是根本没有路，只能挖出去。 */
export const ENCLOSED = 'enclosed'
export const UNKNOWN = 'unknown'

/** 从错误消息判定失败类型（sidecar 里那些错误本来就带这些词）。 */
export function classifyFailure(error) {
  const text = String(error && error.message ? error.message : error || '')
  if (/周围找过了|附近没有|没有 oak|unknown block/.test(text)) return NO_TARGET
  // mineflayer 的原话是「No path to the goal!」，中间有个 the——以前的
  // `path to goal` 匹配不上，于是全部落到 unknown，走的是 retry/switch，
  // 而不是"够不着"那条路（线上日志里 cause=unknown 就是这么来的）。
  if (/够不着|走不到|太远|no ?path|path to (the )?goal|unreachable/i.test(text)) return UNREACHABLE
  if (/timeout|超时/.test(text)) return TIMEOUT
  if (/没有床|背包里没有|附近没有床|need|不能|睡不了/.test(text)) return ENV
  return UNKNOWN
}

/**
 * 该不该改成"挖出去"。
 *
 * 两个信号任一成立就算：
 * - `boxed`：四面墙的几何判据（最准，但看不见"只有一侧空、其实也出不去"）；
 * - `stuckFailures`：连续几次移动类目标失败，而她的坐标几乎没动。
 *
 * 为什么要有第二条：2026-11-14 她卡在一条 1 格宽的竖井里，某一侧恰好有一格
 * 空气，几何判据判 false，于是还在原地 retry/switch，日志里刷的全是
 * `cause: unknown`。人一步没挪，这比"四面都是墙"更该认账。
 */
export function escalateToDigOut({ stuckFailures = 0, threshold = 3, boxed = false } = {}) {
  if (boxed) return true
  return Number(stuckFailures) >= Number(threshold)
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
  // 被围住优先于"失败到上限就换活"：换活换的还是同一条走不动的路，
  // 2026-11-14 线上就是这么每 30 秒刷一次 explore、刷了 169 次。
  if (cause === ENCLOSED) return { action: 'dig_out', reason: '四周都是石头，先挖出去' }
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

/**
 * 从"走过的地方"里挑一个点：她刚才站过，所以一定走得到。
 *
 * 盲选 16 格外的点会落在山体/半空里，寻路直接 noPath（实测 47 个动作里 11 次自救
 * 大多是这么来的）。优先回头去一个已验证可达的位置。
 */
export function pickKnownGood({ history, seed = 0, minAge = 3 }) {
  const list = (history || []).filter(
    (p) => p && Number.isFinite(p.x) && Number.isFinite(p.y) && Number.isFinite(p.z),
  )
  if (list.length <= minAge) return null
  // 挑"稍微早一点"的那条：离现在不远不近，不会原地打转
  const index = list.length - 1 - minAge - (Math.abs(Math.trunc(seed)) % Math.max(1, list.length - minAge))
  const pick = list[Math.max(0, index)]
  return { x: Math.round(pick.x), y: Math.round(pick.y), z: Math.round(pick.z) }
}

export function switchTo({ position, history, seed = 0, distance = SWITCH_DISTANCE }) {
  const dirs = [
    { dx: 0, dz: -1, name: '北' },
    { dx: 1, dz: 0, name: '东' },
    { dx: 0, dz: 1, name: '南' },
    { dx: -1, dz: 0, name: '西' },
  ]
  const dir = dirs[Math.abs(Math.trunc(seed)) % dirs.length]
  const known = pickKnownGood({ history, seed })
  if (known) {
    return {
      kind: 'explore',
      x: known.x,
      y: known.y,
      z: known.z,
      known: true,
      note: '回去刚才走过的地方转转',
    }
  }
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

/**
 * 被围住时往上一跳的目标。
 *
 * 不一次挖到地表：直接 tunnel 到 40 格高的地表连试两次都超时（88 秒 ×2），
 * 而只挖 5 格的短跳一次就上去了。所以拆成小跳，一跳一跳往上啃。
 */
/**
 * 挖隧道自救时挑方向：四面里选“正前方两格（脚+头）要挖的方块最少”的一边。
 *
 * 为什么不继续用 pathfinder 的 canDig：它只挖水平路径上的方块，**不会向上挖
 * 天花板**。原来那个自救目标定在她头顶 5 格，结构上就到不了——线上 855 次
 * escape_hop 里 841 次是 `tunnel timeout after 88000ms`，一跳 88 秒。
 * 现在改成自己挑方向、亲手挖两格高隧道。
 *
 * `solidCount(dx, dz)` 由调用方给（返回该方向脚+头两格的实心数），这一层是纯函数。
 * 平手时按 东/南/西/北 的顺序取第一个。
 */
export function pickTunnelDirection({ solidCount } = {}) {
  if (typeof solidCount !== 'function') return null
  const dirs = [
    { name: '东', dx: 1, dz: 0 },
    { name: '南', dx: 0, dz: 1 },
    { name: '西', dx: -1, dz: 0 },
    { name: '北', dx: 0, dz: -1 },
  ]
  let best = null
  for (const dir of dirs) {
    const count = Number(solidCount(dir.dx, dir.dz))
    if (!Number.isFinite(count)) continue
    if (!best || count < best.count) best = { ...dir, count }
  }
  return best
}

/**
 * 她是不是被夹在一条 1 格宽的竖井/通道里：脚那一层和头那一层的四面都是实心。
 *
 * 为什么不用「头顶也实心」当判据：线上她正是从一条竖井往上挖，头顶已经是空气，
 * 但四面还是墙——那种状态下 explore 依然永远 noPath，所以必须按「四面」判。
 *
 * `isSolid(dx, dy, dz)` 由调用方给（相对她脚下方块的偏移），这样这层判断是纯的，
 * 不用起 mineflayer 也能测。
 */
export function boxedIn(isSolid) {
  if (typeof isSolid !== 'function') return false
  const around = [
    [1, 0, 0],
    [-1, 0, 0],
    [0, 0, 1],
    [0, 0, -1],
    [1, 1, 0],
    [-1, 1, 0],
    [0, 1, 1],
    [0, 1, -1],
  ]
  return around.every(([dx, dy, dz]) => isSolid(dx, dy, dz))
}

/** 自救探路的四个落点：离她 `steps` 格、同一高度的四个正方向。 */
export function escapeProbeTargets(position, steps = 5) {
  const p = position || {}
  const x = Math.floor(Number(p.x))
  const y = Math.floor(Number(p.y))
  const z = Math.floor(Number(p.z))
  if (![x, y, z].every(Number.isFinite)) return []
  return [
    { x: x + steps, y, z },
    { x: x - steps, y, z },
    { x, y, z: z + steps },
    { x, y, z: z - steps },
  ]
}

/**
 * 自救到底算不算"出来了"：规划器给出的路要真的能走 `minSteps` 格。
 *
 * 旧判据是「四面里有一面不再是实心」（`!sealedInside()`）或「水平挪了 2 格」，
 * 两种都会把 1 格凹龛当成出口：2026-11-19 她在同一个 3 格大的石头口袋里两头都
 * 报过 `escape_out`，可 4 格外的路照样 `noPath`，于是出去→卡住→再自救，空转。
 */
export function pathGetsOut(result, minSteps = 5) {
  if (!result || result.status !== 'success') return false
  const path = Array.isArray(result.path) ? result.path : []
  return path.length >= Math.max(1, Number(minSteps) || 1)
}

/**
 * 被打断的自救接着挖：同一地点、30 分钟内，把上一轮的跳数带过来。
 *
 * 旧行为是每来一次新的 explore 失败就新开一个 `escape`、`done` 归 0：
 * 2026-11-19 实测 done 走到 4→7→10→14 后突然重置，16 跳的上限永远到不了。
 */
export function resumeEscapeHops(previous, position, now, ttlMs = 30 * 60_000) {
  if (!previous) return 0
  const done = Number(previous.done)
  if (!Number.isFinite(done) || done <= 0) return 0
  const at = Number(previous.at)
  if (!Number.isFinite(at) || now - at > ttlMs) return 0
  const p = position || {}
  const dx = Number(p.x) - Number(previous.x)
  const dz = Number(p.z) - Number(previous.z)
  if (!Number.isFinite(dx) || !Number.isFinite(dz)) return 0
  // 位置差超过 3 格说明她已经换地方了，旧跳数不认。
  if (Math.hypot(dx, dz) > 3) return 0
  return Math.floor(done)
}
