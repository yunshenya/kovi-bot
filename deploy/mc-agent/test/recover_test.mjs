// 失败分类与自救。
//
// 跑法：node deploy/mc-agent/test/recover_test.mjs
import {
  ENV,
  NO_TARGET,
  TIMEOUT,
  UNKNOWN,
  UNREACHABLE,
  classifyFailure,
  recoveryFor,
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

console.log(failed === 0 ? '\nrecover.js: 全部通过' : `\nrecover.js: ${failed} 条失败`)
process.exit(failed === 0 ? 0 : 1)
