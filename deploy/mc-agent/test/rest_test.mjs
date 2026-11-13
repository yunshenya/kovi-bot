// 休息：不能一直玩。
//
// 跑法：node deploy/mc-agent/test/rest_test.mjs
import { ACTIVE_GOALS, ACTIVE_MS, REST_MS, isNight, restAction, restUntil, shouldRest } from '../rest.js'

let failed = 0
function check(name, ok, detail) {
  if (ok) console.log(`  ok   ${name}`)
  else {
    failed++
    console.log(`  FAIL ${name}${detail ? ' :: ' + detail : ''}`)
  }
}

const now = 10_000_000

// 干够时间就要歇
check('刚上手不该歇', shouldRest({ activeSince: now - 60_000, goalsDone: 0, now }) === false)
check('忙了 25 分钟要歇', shouldRest({ activeSince: now - ACTIVE_MS, goalsDone: 0, now }) === true)
check('忙了 24 分钟还不用歇', shouldRest({ activeSince: now - ACTIVE_MS + 60_000, goalsDone: 0, now }) === false)
// 做够件数也要歇
check(`做完 ${ACTIVE_GOALS} 件要歇`, shouldRest({ activeSince: now - 60_000, goalsDone: ACTIVE_GOALS, now }) === true)
check('做完 14 件还不用歇', shouldRest({ activeSince: now - 60_000, goalsDone: ACTIVE_GOALS - 1, now }) === false)
// 刚歇过就别连着歇
check('刚歇过 1 分钟不歇', shouldRest({ activeSince: now - ACTIVE_MS * 2, goalsDone: 50, lastRestAt: now - 60_000, now }) === false)
check('歇完 8 分钟后又可以歇', shouldRest({ activeSince: now - ACTIVE_MS, goalsDone: 0, lastRestAt: now - REST_MS, now }) === true)

// 休息时长
check('休息 8 分钟', restUntil(now) === now + REST_MS, String(restUntil(now) - now))

// 夜里与睡觉
check('13000 是夜晚', isNight(13000) === true)
check('20000 是夜晚', isNight(20000) === true)
check('1000 不是夜晚', isNight(1000) === false)
check('23000 天亮了', isNight(23000) === false)
check('脏输入不算夜晚', isNight('x') === false && isNight(undefined) === false)
check('夜里有床就睡', restAction({ timeOfDay: 15000, hasBed: true }).kind === 'sleep')
check('夜里没床就站着歇', restAction({ timeOfDay: 15000, hasBed: false }).kind === 'idle')
check('白天都站着歇', restAction({ timeOfDay: 1000, hasBed: true }).kind === 'idle')

console.log(failed === 0 ? '\nrest.js: 全部通过' : `\nrest.js: ${failed} 条失败`)
process.exit(failed === 0 ? 0 : 1)
