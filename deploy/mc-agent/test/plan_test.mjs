// 计划：建计划 → 逐步推进 → 失败重试/重规划。
//
// 跑法：node deploy/mc-agent/test/plan_test.mjs
import {
  MAX_STEP_FAILURES,
  createPlan,
  describePlan,
  markDone,
  markFailed,
  nextStep,
  planFinished,
  stepLabel,
} from '../plan.js'

let failed = 0
function check(name, ok, detail) {
  if (ok) console.log(`  ok   ${name}`)
  else {
    failed++
    console.log(`  FAIL ${name}${detail ? ' :: ' + detail : ''}`)
  }
}

// 「造个房子」：先攒木头、再盖、最后放张床
const plan = createPlan(
  [
    { kind: 'gather', block: 'oak_log', count: 32, note: '攒木头' },
    { kind: 'build', block: 'oak_planks', x: 10, y: 64, z: 10, w: 5, d: 5, h: 4 },
    { kind: 'sleep' },
  ],
  { now: 1000, source: 'brain' },
)
check('计划建起来了', plan && plan.steps.length === 3, JSON.stringify(plan && plan.steps.length))
check('第一步是采集', nextStep(plan).step.kind === 'gather')
check('摘要能读', describePlan(plan).includes('计划 0/3'), describePlan(plan))
check('摘要里有第一步', describePlan(plan).includes('采 oak_log×32'), describePlan(plan))

// 推进
markDone(plan, 0)
check('做完一步后指向第二步', nextStep(plan).index === 1 && nextStep(plan).step.kind === 'build')
check('摘要显示 1/3', describePlan(plan).includes('计划 1/3'), describePlan(plan))
check('还没结束', planFinished(plan) === false)

markDone(plan, 1)
markDone(plan, 2)
check('全做完', planFinished(plan) === true)
check('做完了就没有下一步', nextStep(plan) === null)

// 失败：第一次重试，第二次放弃并要求重规划
const p2 = createPlan([{ kind: 'gather', block: 'oak_log', count: 8 }])
const first = markFailed(p2, 0)
check('第一次失败要重试', first.retry === true && first.replan === false, JSON.stringify(first))
check('重试时还指着同一步', nextStep(p2).index === 0)
const second = markFailed(p2, 0)
check(
  `第 ${MAX_STEP_FAILURES} 次失败要重规划`,
  second.retry === false && second.replan === true,
  JSON.stringify(second),
)
check('放弃的步骤不再挡路', nextStep(p2) === null)
check('摘要标出放弃了', describePlan(p2).includes('放弃 1 步'), describePlan(p2))
check('放弃也算计划结束', planFinished(p2) === true)

// 脏输入：不好的步骤丢掉，一个都不剩就返回 null
check('空数组 → null', createPlan([]) === null)
check('非数组 → null', createPlan('nope') === null)
check('未知类型被丢', createPlan([{ kind: 'dance' }, { kind: 'sleep' }]).steps.length === 1)
check('采集缺方块被丢', createPlan([{ kind: 'gather' }]) === null)
check('步数上限', createPlan(Array.from({ length: 20 }, () => ({ kind: 'sleep' }))).steps.length <= 8)

// 数值裁剪：count/w/d/h 超范围要夹紧，别把 3000 格的房子塞给执行器
const clamped = createPlan([{ kind: 'build', block: 'oak_planks', w: 999, d: -5, h: 100, x: 1, y: 2, z: 3 }])
check(
  '尺寸被夹到合理范围',
  clamped.steps[0].w === 16 && clamped.steps[0].d === 1 && clamped.steps[0].h === 8,
  JSON.stringify(clamped.steps[0]),
)
const bigCount = createPlan([{ kind: 'gather', block: 'oak_log', count: 99999 }])
check('数量被夹到 256', bigCount.steps[0].count === 256, String(bigCount.steps[0].count))

// 步骤描述
check('描述：采集', stepLabel({ kind: 'gather', block: 'oak_log', count: 4 }) === '采 oak_log×4')
check('描述：建造', stepLabel({ kind: 'build', block: 'oak_planks' }).includes('盖 oak_planks'))
check('描述：睡觉', stepLabel({ kind: 'sleep' }) === '睡觉')

console.log(failed === 0 ? '\nplan.js: 全部通过' : `\nplan.js: ${failed} 条失败`)
process.exit(failed === 0 ? 0 : 1)
