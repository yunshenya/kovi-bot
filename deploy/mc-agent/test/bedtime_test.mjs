// 作息：到点下线。
//
// 跑法：node deploy/mc-agent/test/bedtime_test.mjs
import { DEFAULT_END, DEFAULT_START, inBedtime, msUntilWake, parseHour } from '../bedtime.js'

let failed = 0
function check(name, ok, detail) {
  if (ok) console.log(`  ok   ${name}`)
  else {
    failed++
    console.log(`  FAIL ${name}${detail ? ' :: ' + detail : ''}`)
  }
}

const at = (hour, minute = 0) => {
  const d = new Date(2026, 10, 13, hour, minute, 0, 0)
  return d
}

// 默认 23:00–07:00
check('22:59 还没睡', inBedtime({ now: at(22, 59) }) === false)
check('23:00 该睡了', inBedtime({ now: at(23, 0) }) === true)
check('02:00 该睡了', inBedtime({ now: at(2) }) === true)
check('06:59 还在睡', inBedtime({ now: at(6, 59) }) === true)
check('07:00 该起了', inBedtime({ now: at(7) }) === false)
check('12:00 醒着', inBedtime({ now: at(12) }) === false)

// 不跨零点
check('9–17 的窗口：10 点在', inBedtime({ now: at(10), startHour: 9, endHour: 17 }) === true)
check('9–17 的窗口：18 点不在', inBedtime({ now: at(18), startHour: 9, endHour: 17 }) === false)
check('起睡同小时 = 不睡', inBedtime({ now: at(23), startHour: 23, endHour: 23 }) === false)

// 跨零点窗口 1–5
check('1–5：3 点在', inBedtime({ now: at(3), startHour: 1, endHour: 5 }) === true)
check('1–5：0 点不在', inBedtime({ now: at(0), startHour: 1, endHour: 5 }) === false)

// 还要睡多久
check('23:00 睡 → 8 小时后起', msUntilWake({ now: at(23), startHour: 23, endHour: 7 }) === 8 * 3600_000)
check('02:00 睡 → 5 小时后起', msUntilWake({ now: at(2), startHour: 23, endHour: 7 }) === 5 * 3600_000)
check('醒着时返回 0', msUntilWake({ now: at(12), startHour: 23, endHour: 7 }) === 0)

// 环境变量解析
check('合法小时', parseHour('21', DEFAULT_START) === 21)
check('非法退回默认', parseHour('abc', DEFAULT_START) === DEFAULT_START)
check('越界退回默认', parseHour('99', DEFAULT_START) === DEFAULT_START && parseHour('-3', DEFAULT_END) === DEFAULT_END)
check('默认是 23→7', DEFAULT_START === 23 && DEFAULT_END === 7)

console.log(failed === 0 ? '\nbedtime.js: 全部通过' : `\nbedtime.js: ${failed} 条失败`)
process.exit(failed === 0 ? 0 : 1)
