// 「附近没有目标方块」的自救：换方向走 30 格。
//
// 跑法：node deploy/mc-agent/test/roam_test.mjs
import { DIRECTIONS, MAX_ROAMS, ROAM_DISTANCE, pickStandableY, roamTarget, shouldKeepRoaming } from '../roam.js'

let failed = 0
function check(name, ok, detail) {
  if (ok) console.log(`  ok   ${name}`)
  else {
    failed++
    console.log(`  FAIL ${name}${detail ? ' :: ' + detail : ''}`)
  }
}

const from = { x: 34.7, y: 68.2, z: -284.4 }

// 第一次往北走 30 格（线上她站在 34,68,-284，北边大概率有树）
const first = roamTarget({ ...from, attempt: 0 })
check('第一次往北', first.direction === '北', first.direction)
check('距离 30 格', Math.abs(first.z - Math.round(from.z)) === ROAM_DISTANCE, JSON.stringify(first))
check('坐标取整', Number.isInteger(first.x) && Number.isInteger(first.y) && Number.isInteger(first.z), JSON.stringify(first))
check('y 不变（不主动换层）', first.y === Math.round(from.y))

// 四个方向轮换，不能每次都撞同一个方向
const dirs = [0, 1, 2, 3].map((attempt) => roamTarget({ ...from, attempt }).direction)
check('前四次方向各不相同', new Set(dirs).size === 4, dirs.join(','))
check('四个方向 = 东南西北', dirs.join('') !== '' && DIRECTIONS.length === 4, dirs.join(','))

// 第五次回到第一个方向（循环，不是越走越远）
const fifth = roamTarget({ ...from, attempt: 4 })
check('第五次回到北', fifth.direction === '北', fifth.direction)

// 每次的目标点确实不同
const points = [0, 1, 2, 3].map((attempt) => {
  const t = roamTarget({ ...from, attempt })
  return t.x + ',' + t.z
})
check('四个目标点互不相同', new Set(points).size === 4, points.join(' | '))

// 次数上限：走三次就不再瞎转
check('0 次还能走', shouldKeepRoaming({ attempt: 0 }) === true)
check('走两次还能走', shouldKeepRoaming({ attempt: 2 }) === true)
check('满三次就别走了（去报"周围找过了"）', shouldKeepRoaming({ attempt: MAX_ROAMS }) === false)
check('超过上限更别走', shouldKeepRoaming({ attempt: MAX_ROAMS + 5 }) === false)

// 脏输入不能崩：roams 可能是 undefined/NaN/字符串
check('undefined 当 0 次', roamTarget({ ...from, attempt: undefined }).direction === '北')
check('NaN 当 0 次', roamTarget({ ...from, attempt: Number.NaN }).direction === '北')
check('字符串数字也认', roamTarget({ ...from, attempt: '1' }).direction === '东')
check('负数不会越界', ['北', '东', '南', '西'].includes(roamTarget({ ...from, attempt: -1 }).direction), roamTarget({ ...from, attempt: -1 }).direction)

// ── 目标点该站哪一层 ────────────────────────────────────────────────────
// 假地形：y<=64 实心，65 起空气
const flat = (x, y, z) => y <= 64
// 站立层 = 实心方块的上一格（脚踩在方块顶上）
check(
  '平地：站在 65（地面方块是 64）',
  pickStandableY({ x: 0, z: 0, fromY: 86, isSolid: flat }) === 65,
  String(pickStandableY({ x: 0, z: 0, fromY: 86, isSolid: flat })),
)

// 山包：目标点那一列地面在 y=70
const hill = (x, y, z) => (x === 30 ? y <= 70 : y <= 64)
check('山包：站在山上的那层（71）', pickStandableY({ x: 30, z: 0, fromY: 64, isSolid: hill }) === 71, String(pickStandableY({ x: 30, z: 0, fromY: 64, isSolid: hill })))

// 悬空/深坑：整列都没有落脚点 → null（调用方保留原 y）
check('那一列没落脚点 → null', pickStandableY({ x: 0, z: 0, fromY: 86, isSolid: () => false }) === null)

// 头顶只有一格空（y 与 y+1 都被占）→ 不算可站
const cramped = (x, y, z) => y !== 65 // 只有 65 是空气，头顶站不开
check(
  '只有一格空气 → 找不到落脚点',
  pickStandableY({ x: 0, z: 0, fromY: 86, isSolid: cramped }) === null,
  String(pickStandableY({ x: 0, z: 0, fromY: 86, isSolid: cramped })),
)

// 脏输入
check('没有 isSolid 返回 null', pickStandableY({ x: 0, z: 0, fromY: 86 }) === null)

console.log(failed === 0 ? '\nroam.js: 全部通过' : `\nroam.js: ${failed} 条失败`)
process.exit(failed === 0 ? 0 : 1)
