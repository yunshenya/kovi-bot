// 保命：跑与躲。
//
// 跑法：node deploy/mc-agent/test/survive_test.mjs
import {
  DEATH_STREAK,
  FLEE_HP,
  SHELTER_MS,
  deathStreak,
  homeFromEnv,
  recentDeaths,
  shelterGoal,
  shouldFlee,
} from '../survive.js'

let failed = 0
function check(name, ok, detail) {
  if (ok) console.log(`  ok   ${name}`)
  else {
    failed++
    console.log(`  FAIL ${name}${detail ? ' :: ' + detail : ''}`)
  }
}

// 线上现场：血 20 也不该站着挨打——血低于 12 且怪在 4 格内就先跑
check('血 20、怪 5 格外：不用跑', shouldFlee({ hp: 20, distance: 5 }) === false)
check(`血 ${FLEE_HP - 1}、怪贴脸：跑`, shouldFlee({ hp: FLEE_HP - 1, distance: 3 }) === true)
check('血 60%（12）、怪贴脸：不跑（还能打）', shouldFlee({ hp: FLEE_HP, distance: 3 }) === false)
check('血 10、怪在 8 格外但正在追：跑', shouldFlee({ hp: 10, distance: 8, targeted: true }) === true)
check('血 6 一律跑', shouldFlee({ hp: 6, distance: 99 }) === true)

// 死亡计数
const now = 1_000_000
check('窗口内的死算数', recentDeaths([now - 1000, now - 2000], now) === 2)
check('窗口外的死不算', recentDeaths([now - 600_000], now) === 0)
check('脏输入不崩', recentDeaths([null, 'x', Number.NaN], now) === 0)

const streak = deathStreak({ deaths: [now - 1000, now - 2000], now })
check('连续死两次 → 进躲避模式', streak.shelter === true && streak.until === now + SHELTER_MS, JSON.stringify(streak))
check('只死一次 → 不进', deathStreak({ deaths: [now - 1000], now }).shelter === false)
check('死的次数够但太早 → 不进', deathStreak({ deaths: [now - 600_000, now - 700_000], now }).shelter === false)
check('阈值写在常量里', DEATH_STREAK === 2)

// 回家
const home = { x: 34, y: 66, z: -288 }
const far = shelterGoal({ position: { x: 100, y: 70, z: -100 }, home })
check('离家很远 → 给一个 goto', far && far.kind === 'goto' && far.x === 34 && far.z === -288, JSON.stringify(far))
check('已经在家附近 → 不用走', shelterGoal({ position: { x: 36, y: 66, z: -286 }, home }) === null)
check('没有家坐标 → null', shelterGoal({ position: { x: 1, y: 2, z: 3 }, home: null }) === null)

// 家坐标来源
const env = homeFromEnv({ MC_HOME_X: '10', MC_HOME_Y: '64', MC_HOME_Z: '20' })
check('env 里配了就用 env', env.x === 10 && env.y === 64 && env.z === 20, JSON.stringify(env))
const fallback = homeFromEnv({})
check('没配就用默认基地', fallback.x === 34 && fallback.z === -288, JSON.stringify(fallback))

// 场景串起来：15 分钟死 4 次 → 必须进躲避
const deaths = [now - 60_000, now - 240_000, now - 480_000, now - 700_000]
check('15 分钟死 4 次 → 躲避', deathStreak({ deaths, now }).shelter === true)

console.log(failed === 0 ? '\nsurvive.js: 全部通过' : `\nsurvive.js: ${failed} 条失败`)
process.exit(failed === 0 ? 0 : 1)
