// 「附近没有目标方块」时的自救：换个方向走一段再找。
//
// 线上现场：让她砍 4 个原木，她站在一片空地上，`findBlocks(24)` 一个都没有，
// 于是 stepGather 直接抛错——失败三次目标就 stalled，她只能干等着人再喊一次。
// 其实往前挪三十格大概率就有树了。
export const DIRECTIONS = [
  { dx: 0, dz: -1, name: '北' },
  { dx: 1, dz: 0, name: '东' },
  { dx: 0, dz: 1, name: '南' },
  { dx: -1, dz: 0, name: '西' },
]

export const ROAM_DISTANCE = 30
export const MAX_ROAMS = 3

/** 这次该往哪走：按尝试次数轮换方向，别每次都撞同一棵树（空树）。 */
export function roamTarget({ x, y, z, attempt = 0, distance = ROAM_DISTANCE }) {
  const index = Math.abs(Math.trunc(Number(attempt) || 0)) % DIRECTIONS.length
  const dir = DIRECTIONS[index]
  return {
    x: Math.round(x) + dir.dx * distance,
    y: Math.round(y),
    z: Math.round(z) + dir.dz * distance,
    direction: dir.name,
    distance,
  }
}

/**
 * 目标点该站在哪一层：从 `fromY + range` 往下扫，找"脚下有实心、头顶两格空"的位置。
 *
 * 第一版直接把她的 y 当目标 y——平地上就 22 格高差，GoalNear 永远不可达，
 * 三个方向全部 25 秒超时（线上实测 goal_roam 全 FAIL）。
 */
export function pickStandableY({ x, z, fromY, isSolid, up = 8, down = 40 }) {
  if (typeof isSolid !== 'function') return null
  const base = Math.round(fromY)
  // 从上方往下扫：地面可能比她低几十格（她在山脊上、目标在平地）。
  for (let y = base + up; y >= base - down; y--) {
    // 站在 y 上：y-1 要有方块，y 与 y+1 要空
    if (isSolid(x, y - 1, z) && !isSolid(x, y, z) && !isSolid(x, y + 1, z)) return y
  }
  return null
}

/** 还该不该继续换方向找（走太多次就是这片区域真的没有）。 */
export function shouldKeepRoaming({ attempt = 0, maxRoams = MAX_ROAMS }) {
  return (Number(attempt) || 0) < maxRoams
}
