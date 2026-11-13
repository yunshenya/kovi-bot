// 在线人数口径：tab 列表 vs 视野内实体。
//
// 跑法：node deploy/mc-agent/test/players_test.mjs
import { summarisePlayers } from '../players.js'

let failed = 0
function check(name, ok, detail) {
  if (ok) console.log(`  ok   ${name}`)
  else {
    failed++
    console.log(`  FAIL ${name}${detail ? ' :: ' + detail : ''}`)
  }
}

// 真实故障现场：服务器 list 说 2 人，其中 wiseman_python 不在视野里
const realWorld = summarisePlayers(
  [
    { name: 'yunxi4869', hasEntity: true, distance: 0 },
    { name: 'wiseman_python', hasEntity: false, distance: Number.NaN },
  ],
  'yunxi4869',
)
check('在线人数按 tab 列表算（2 人）', realWorld.online.count === 2, JSON.stringify(realWorld.online))
check('名字里有远处的人', realWorld.online.names.includes('wiseman_python'))
check('"除了她还有几个"= 1', realWorld.online.others === 1, String(realWorld.online.others))
check('视野内只有她自己 → 附近为空', realWorld.nearby.length === 0, JSON.stringify(realWorld.nearby))

// 视野内有人时，两个口径都要对
const mixed = summarisePlayers(
  [
    { name: 'yunxi4869', hasEntity: true, distance: 0 },
    { name: 'A', hasEntity: true, distance: 7.4 },
    { name: 'B', hasEntity: true, distance: 2.2 },
    { name: 'C', hasEntity: false, distance: Number.NaN },
  ],
  'yunxi4869',
)
check('在线 4 人', mixed.online.count === 4, String(mixed.online.count))
check('她不在"附近"里', !mixed.nearby.some((p) => p.name === 'yunxi4869'), JSON.stringify(mixed.nearby))
check('附近按距离排序', mixed.nearby.map((p) => p.name).join(',') === 'B,A', JSON.stringify(mixed.nearby))
check('距离取整', mixed.nearby[0].distance === 2 && mixed.nearby[1].distance === 7, JSON.stringify(mixed.nearby))

// 边界：没有人 / 全是无效条目
const empty = summarisePlayers([], 'yunxi4869')
check('没人时在线 0', empty.online.count === 0 && empty.nearby.length === 0, JSON.stringify(empty))
const junk = summarisePlayers([null, { name: '' }, { name: 'X' }], 'yunxi4869')
check('空名字被丢掉', junk.online.names.join(',') === 'X', JSON.stringify(junk.online.names))
check('没有距离的人不算附近', junk.nearby.length === 0, JSON.stringify(junk.nearby))

// 名字排序稳定（diff 才不会因为顺序抖动误报"有人上下线"）
const orderA = summarisePlayers([{ name: 'b', hasEntity: false }, { name: 'a', hasEntity: false }], 'x')
const orderB = summarisePlayers([{ name: 'a', hasEntity: false }, { name: 'b', hasEntity: false }], 'x')
check('名单顺序稳定', orderA.online.names.join(',') === orderB.online.names.join(','), orderA.online.names.join(','))

console.log(failed === 0 ? '\nplayers.js: 全部通过' : `\nplayers.js: ${failed} 条失败`)
process.exit(failed === 0 ? 0 : 1)
