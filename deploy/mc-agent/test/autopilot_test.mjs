// 自选目标：没人喊她时该干什么。
//
// 跑法：node deploy/mc-agent/test/autopilot_test.mjs
import { chooseIdleGoal, goalFromIdleChoice, planHint } from '../autopilot.js'

let failed = 0
function check(name, ok, detail) {
  if (ok) console.log(`  ok   ${name}`)
  else {
    failed++
    console.log(`  FAIL ${name}${detail ? ' :: ' + detail : ''}`)
  }
}

const day = { timeOfDay: 6000 }
const night = { timeOfDay: 15000 }
const inv = (list) => list.map(([name, count]) => ({ name, count }))

// 已经在做目标，或者有计划没做完 → 不要再自选
check('有目标时不自选', chooseIdleGoal({ state: { ...day, goal: { kind: 'gather' } } }) === null)
check(
  '有计划未完成时不自选',
  chooseIdleGoal({ state: { ...day, plan: { steps: [{ done: false }] } } }) === null,
)
check(
  '计划全做完就该自选',
  chooseIdleGoal({ state: { ...day, plan: { steps: [{ done: true }] }, inventory: inv([['oak_log', 0]]) } }) !== null,
)

// 空手（线上最常见）：先攒木头
const empty = chooseIdleGoal({ state: { ...day, inventory: [] } })
check('空手先去砍树', empty.kind === 'gather' && empty.block === 'oak_log', JSON.stringify(empty))
// 一次只采 6 个：做完就能换花样（16 个要砍好几分钟，看着像不动）
check('一次只要 6 个', empty.count === 6, String(empty.count))

// 木头够了、白天 → 出去逛（不能站着不动）
const wood = chooseIdleGoal({ state: { ...day, inventory: inv([['oak_log', 32]]) }, seed: 1 })
check('木头够了就探索', wood.kind === 'explore', JSON.stringify(wood))
check('探索有方向和 40 格', Boolean(wood.direction) && wood.distance === 40, JSON.stringify(wood))

// 空手但木板/木棍齐了：先做把木剑（线上 365 次死亡里 180 次是空手硬打）
const swordless = chooseIdleGoal({
  state: { ...day, inventory: inv([['oak_log', 32], ['oak_planks', 8], ['stick', 4]]) },
})
check('空手有材料 → 先做木剑', swordless.kind === 'craft' && swordless.item === 'wooden_sword', JSON.stringify(swordless))
const armed = chooseIdleGoal({
  state: { ...day, inventory: inv([['oak_log', 32], ['oak_planks', 8], ['stick', 4], ['stone_sword', 1]]) },
})
check('已经有剑 → 不再做', armed.kind === 'explore', JSON.stringify(armed))
const noStick = chooseIdleGoal({ state: { ...day, inventory: inv([['oak_log', 32], ['oak_planks', 8]]) } })
check('材料不齐就不抢别的活', noStick.kind === 'explore', JSON.stringify(noStick))

// 探索方向会随 seed 变（不是永远往北）
const dirs = [0, 1, 2, 3].map((seed) => chooseIdleGoal({ state: { ...day, inventory: inv([['oak_log', 32]]) }, seed }).direction)
check('四个方向都能挑到', new Set(dirs).size === 4, dirs.join(','))

// 饿了：先弄吃的
const hungry = chooseIdleGoal({ state: { ...day, food: 5, inventory: inv([['oak_log', 32]]) } })
check('饿了去弄吃的', hungry.kind === 'gather' && hungry.block === 'wheat', JSON.stringify(hungry))

// 夜里且地上真有一张床：去睡
const bed = chooseIdleGoal({
  state: { ...night, nearby: ['bed'], inventory: inv([['oak_log', 32]]) },
})
check('夜里有床就去睡觉', bed.kind === 'sleep', JSON.stringify(bed))

// 夜里但没床：不睡（否则 goal 会一直失败）
const noBed = chooseIdleGoal({ state: { ...night, inventory: inv([['oak_log', 32]]) } })
check('没床不许睡', noBed.kind !== 'sleep', JSON.stringify(noBed))

// 背包里带着床、但地上没摆：也不睡（她不会自己摆床，执行器只会找已放置的床）
const carried = chooseIdleGoal({
  state: { ...night, inventory: inv([['oak_log', 32], ['white_bed', 2]]) },
})
check('带着床但没摆出来，不许睡', carried.kind !== 'sleep', JSON.stringify(carried))

// 血太少：不要挑活干（先保命，交给 reflex）
const hurt = chooseIdleGoal({ state: { ...night, health: 4, inventory: inv([['oak_log', 32], ['white_bed', 1]]) } })
check('血太少不主动干活', hurt === null || hurt.kind !== 'sleep', JSON.stringify(hurt))

// 自选 → goal 形状
const g = goalFromIdleChoice({ kind: 'gather', block: 'oak_log', count: 16, note: 'x' }, { x: 0, y: 64, z: 0 })
check('采集能落成 goal', g.kind === 'gather' && g.block === 'oak_log' && g.done === 0, JSON.stringify(g))
const e = goalFromIdleChoice({ kind: 'explore', direction: '东', distance: 40 }, { x: 10, y: 64, z: 10 })
check('探索落成坐标 40 格外的点', e.x === 50 && e.z === 10, JSON.stringify(e))
check('探索北边是 z-40', goalFromIdleChoice({ kind: 'explore', direction: '北', distance: 40 }, { x: 0, y: 64, z: 0 }).z === -40)
check('没有位置就不探索', goalFromIdleChoice({ kind: 'explore', direction: '北' }, null) === null)

// ── 多步任务的提示 ──────────────────────────────────────────────────────
// 光在卡片里写"多步的活先立计划"没用：20 分钟一次 mc_bot_plan 都没被调用。
check(
  '正在盖房子 → 提示先立计划',
  String(planHint({ goal: { kind: 'build' } })).includes('mc_bot_plan'),
  String(planHint({ goal: { kind: 'build' } })),
)
check('正在挖矿道 → 提示', String(planHint({ goal: { kind: 'tunnel' } })).includes('mc_bot_plan'))
check('正在种地 → 提示', String(planHint({ goal: { kind: 'farm' } })).includes('mc_bot_plan'))
check('只是采木头 → 不提示', planHint({ goal: { kind: 'gather' } }) === null)
check(
  '主人说要造房子 → 提示',
  String(planHint({ recentChat: [{ message: '帮我造个小屋' }] })).includes('mc_bot_plan'),
  String(planHint({ recentChat: [{ message: '帮我造个小屋' }] })),
)
check('主人只是闲聊 → 不提示', planHint({ recentChat: [{ message: '在干嘛' }] }) === null)
check(
  '已经有计划 → 不再提示',
  planHint({ recentChat: [{ message: '帮我造个小屋' }], plan: '计划 0/3：…' }) === null,
)
check('空状态不崩', planHint({}) === null && planHint() === null)

console.log(failed === 0 ? '\nautopilot.js: 全部通过' : `\nautopilot.js: ${failed} 条失败`)
process.exit(failed === 0 ? 0 : 1)
