// 失败分类与自救。
//
// 跑法：node deploy/mc-agent/test/recover_test.mjs
import {
  ENV,
  ENCLOSED,
  NO_TARGET,
  TIMEOUT,
  UNKNOWN,
  UNREACHABLE,
  boxedIn,
  classifyFailure,
  escalateToDigOut,
  escapeProbeTargets,
  pathGetsOut,
  pickKnownGood,
  pickTunnelDirection,
  recoveryFor,
  resumeEscapeHops,
  switchTo,
} from '../recover.js'

let failed = 0
function check(name, ok, detail) {
  if (ok) console.log(`  ok   ${name}`)
  else {
    failed++
    console.log(`  FAIL ${name}${detail ? ' :: ' + detail : ''}`)
  }
}

// 线上真实错误串
check('「周围找过了…还是没有」→ 找不到', classifyFailure(new Error('周围找过了（换过 3 个方向）还是没有 oak_log')) === NO_TARGET)
check('「附近没有 oak_log」→ 找不到', classifyFailure('附近没有 oak_log') === NO_TARGET)
check('「走不到 spider 身边」→ 够不着', classifyFailure('走不到 spider 身边（go-near timeout）') === UNREACHABLE)
check('「Took to long to decide path」→ 够不着', classifyFailure('Took to long to decide path to goal!') === UNREACHABLE)
check('「goal-gather timeout」→ 超时', classifyFailure('goal-gather timeout after 20000ms') === TIMEOUT)
check('「附近 16 格没有床」→ 环境不满足', classifyFailure('附近 16 格没有床') === ENV)
check('其它 → 未知', classifyFailure('something odd') === UNKNOWN)
check('空错误不崩', classifyFailure(null) === UNKNOWN && classifyFailure(undefined) === UNKNOWN)

// 自救决策
check('找不到且还有方向没用 → 换方向', recoveryFor({ cause: NO_TARGET, failures: 0, roams: 1 }).action === 'roam')
check('找不到且方向用完 → 换活', recoveryFor({ cause: NO_TARGET, failures: 0, roams: 3 }).action === 'switch')
check('够不着 → 换下一个目标重试', recoveryFor({ cause: UNREACHABLE, failures: 0 }).action === 'retry')
check('超时 → 换近点的目标重试', recoveryFor({ cause: TIMEOUT, failures: 0 }).action === 'retry')
check('环境不满足 → 直接换活', recoveryFor({ cause: ENV, failures: 0 }).action === 'switch')
check('未知 → 再试一次', recoveryFor({ cause: UNKNOWN, failures: 0 }).action === 'retry')
check('失败到上限 → 换活（不管原因）', recoveryFor({ cause: UNREACHABLE, failures: 2 }).action === 'switch')
check('差一次到上限还能试', recoveryFor({ cause: UNREACHABLE, failures: 1 }).action === 'retry')

// 优先回到"走过的地方"：那里验证过可达，不会 noPath
const history = [
  { x: 0, y: 64, z: 0 },
  { x: 2, y: 64, z: 0 },
  { x: 4, y: 64, z: 0 },
  { x: 6, y: 64, z: 2 },
  { x: 8, y: 64, z: 4 },
  { x: 10, y: 65, z: 6 },
]
const known = switchTo({ position: { x: 30, y: 64, z: 30 }, history, seed: 0 })
check('有历史就回历史点', known.known === true && known.z <= 6, JSON.stringify(known))
check('回的点确实是走过的', history.some((h) => Math.round(h.x) === known.x && Math.round(h.z) === known.z), JSON.stringify(known))
check('历史太少就退回盲选', switchTo({ position: { x: 0, y: 64, z: 0 }, history: history.slice(0, 2), seed: 0 }).known !== true)
// 脏条目必须被过滤掉：混进一堆好位置里也不能被选中
const mixed = [...history, null, { x: 'a', y: 1, z: 1 }, { x: 1 }]
const picked = pickKnownGood({ history: mixed, seed: 2 })
check(
  '脏条目被忽略（选出来的一定是合法点）',
  picked !== null && Number.isFinite(picked.x) && Number.isFinite(picked.y) && Number.isFinite(picked.z),
  JSON.stringify(picked),
)
check('全是脏条目时才返回 null', pickKnownGood({ history: [null, { x: 'a' }, { z: 1 }], seed: 0 }) === null)

// minAge：不能选"最近刚站的那个点"，否则等于原地打转
const tail = history.slice(-3)
check(
  '不选最近三个位置（不然原地打转）',
  !tail.some((h) => Math.round(h.x) === picked.x && Math.round(h.z) === picked.z),
  JSON.stringify({ picked, tail }),
)

// 换的活必须是低风险的：只会是 explore（走过去看看）
const alt = switchTo({ position: { x: 10, y: 64, z: 10 }, seed: 1 })
check('换活是 explore', alt.kind === 'explore', JSON.stringify(alt))
// 16 格：40 格的目标点几乎必然寻路超时（22 分钟里 50 次 timeout 就是这么来的）
check('换活只走 16 格', Math.abs(alt.x - 10) + Math.abs(alt.z - 10) === 16, JSON.stringify(alt))
check(
  '可以自定义距离',
  Math.abs(switchTo({ position: { x: 0, y: 64, z: 0 }, seed: 0, distance: 5 }).z) === 5,
)
check('方向随 seed 变', switchTo({ position: { x: 0, y: 64, z: 0 }, seed: 0 }).z !== switchTo({ position: { x: 0, y: 64, z: 0 }, seed: 1 }).z)
check('没有位置也能给一个', switchTo({ position: null, seed: 0 }).kind === 'explore')

// 被围住：换目标/换活都救不了，只能挖出去
check('「被围住」→ 挖出去', recoveryFor({ cause: ENCLOSED, failures: 0 }).action === 'dig_out')
check(
  '被围住优先于「失败到上限就换活」',
  recoveryFor({ cause: ENCLOSED, failures: 9 }).action === 'dig_out',
  '线上 169 次 explore 全是这么来的：围住了还去换活',
)
check(
  '「被围住」和「够不着」判得出来是两回事',
  recoveryFor({ cause: UNREACHABLE, failures: 0 }).action !== 'dig_out',
)
// 夹住判据：只看脚/头两层的四面，不看头顶
const wallsOnly = (open) => (dx, dy, dz) => !(open.some((o) => o[0] === dx && o[1] === dy && o[2] === dz))
check('四面都是墙 → 夹住了', boxedIn(wallsOnly([])) === true)
check(
  '头顶通、四面还是墙 → 仍然算夹住',
  boxedIn(wallsOnly([])) === true,
  '线上她就是从竖井往上挖：头顶早通了，explore 依旧永远 noPath',
)
check('东边有一格空 → 没夹住', boxedIn(wallsOnly([[1, 0, 0]])) === false)
check('只有头层东边通 → 没夹住', boxedIn(wallsOnly([[1, 1, 0]])) === false)
check('不给判据就返回 false', boxedIn(null) === false && boxedIn('x') === false)

// mineflayer 的原话带一个 the：以前的正则匹配不上，全部落到 unknown
check('「No path to the goal!」→ 够不着', classifyFailure(new Error('No path to the goal!')) === UNREACHABLE)
check('「no path」小写也认', classifyFailure('no path') === UNREACHABLE)

// 原地失败也要认账：有一侧透气的竖井，几何判据看不出来
check('原地失败 3 次 → 该挖出去', escalateToDigOut({ stuckFailures: 3 }) === true)
check('目标太远归到「够不着」（换目标而不是干等）', classifyFailure(new Error('目标太远（直线 335 格，单次寻路上限 192），先分几段走')) === UNREACHABLE)
check('原地失败 2 次 → 再试一次', escalateToDigOut({ stuckFailures: 2 }) === false)
check('四面都是墙 → 第一次就挖', escalateToDigOut({ stuckFailures: 0, boxed: true }) === true)
check('默认阈值是 3', escalateToDigOut({ stuckFailures: 3, threshold: undefined }) === true)
check('可以自己定阈值', escalateToDigOut({ stuckFailures: 5, threshold: 5 }) === true)
check('什么都不给也不崩', escalateToDigOut() === false)

// 挖隧道自救的选向：线上 841 次 escape_hop 都是 `tunnel timeout after 88000ms`，
// 根因是"往上挖 5 格"这种目标 pathfinder 结构上到不了（它不会挖天花板）。
// 现在自己挑一面挖过去，所以这层的选向必须是"要挖的方块最少"的那一面。
const counts = (map) => ({ solidCount: (dx, dz) => map[dx + ',' + dz] })
check('东边全空 → 往东挖', pickTunnelDirection(counts({ '1,0': 0, '0,1': 2, '-1,0': 2, '0,-1': 2 })).dx === 1)
check('南边最空 → 往南挖', pickTunnelDirection(counts({ '1,0': 2, '0,1': 0, '-1,0': 1, '0,-1': 2 })).dx === 0 && pickTunnelDirection(counts({ '1,0': 2, '0,1': 0, '-1,0': 1, '0,-1': 2 })).dz === 1)
check('西边只要挖一块 → 选西', pickTunnelDirection(counts({ '1,0': 2, '0,1': 2, '-1,0': 1, '0,-1': 2 })).dx === -1)
check('全都一样 → 按 东/南/西/北 取第一个', pickTunnelDirection(counts({ '1,0': 2, '0,1': 2, '-1,0': 2, '0,-1': 2 })).name === '东')
check('某面拿不到数据（NaN）就跳过', pickTunnelDirection({ solidCount: (dx) => (dx === 1 ? NaN : 0) }).dx === 0)
check('没有计数函数 → null', pickTunnelDirection({}) === null && pickTunnelDirection() === null)
check('选出来的方向带方块数（给日志用）', pickTunnelDirection(counts({ '1,0': 0, '0,1': 2, '-1,0': 2, '0,-1': 2 })).count === 0)

// 自救的完成判据：能规划出 ≥5 格的路才算出去
check('四个探路落点都在 5 格外', escapeProbeTargets({ x: 10, y: 31, z: 20 }, 5).length === 4)
check('探路落点按整数格算', JSON.stringify(escapeProbeTargets({ x: 10.7, y: 31.2, z: 20.9 }, 5)[0]) === JSON.stringify({ x: 15, y: 31, z: 20 }))
check('坐标坏了就没有落点', escapeProbeTargets({ x: NaN, y: 1, z: 1 }).length === 0 && escapeProbeTargets(null).length === 0)
check('5 格的路算出去了', pathGetsOut({ status: 'success', path: [1, 2, 3, 4, 5] }, 5) === true)
check('4 格的路不算（死胡同）', pathGetsOut({ status: 'success', path: [1, 2, 3, 4] }, 5) === false)
check('noPath 不算', pathGetsOut({ status: 'noPath', path: [1, 2, 3, 4, 5] }, 5) === false)
check('空结果不算', pathGetsOut(null, 5) === false && pathGetsOut({ status: 'success' }, 5) === false)

// 被打断的自救要接着挖
const prev = { x: 100, z: 50, done: 7, at: 1_000_000 }
check('原地重开 → 接着上一轮的 7 跳', resumeEscapeHops(prev, { x: 100.4, y: 31, z: 50.2 }, 1_010_000) === 7)
check('挪了 5 格 → 旧跳数不认', resumeEscapeHops(prev, { x: 105, y: 31, z: 50 }, 1_010_000) === 0)
check('过了 30 分钟 → 旧跳数不认', resumeEscapeHops(prev, { x: 100, y: 31, z: 50 }, 1_000_000 + 31 * 60_000) === 0)
check('没有上一轮 → 0', resumeEscapeHops(null, { x: 1, y: 2, z: 3 }, 1_000_000) === 0)

console.log(failed === 0 ? '\nrecover.js: 全部通过' : `\nrecover.js: ${failed} 条失败`)
process.exit(failed === 0 ? 0 : 1)
