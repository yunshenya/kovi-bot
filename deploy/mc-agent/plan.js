// 计划：把"造个房子"这种多步目标拆成几步，跨 tick 保存，逐步推进。
//
// 为什么要有它：线上 86 次目标失败、3 次完成——每次只做一步、失败就 stalled，
// 没有一个"我正在做什么、做到第几步"的东西。计划就是那个东西。
//
// 这里只做纯计算（建/取下一步/标记完成/是否该重规划/给人看的摘要），
// 真正的执行在 agent.js 的 goalTick 里。

export const MAX_STEPS = 8
export const MAX_STEP_FAILURES = 2

/** 允许的步骤类型：就是她能做的那些目标，外加"走过去"。 */
const STEP_KINDS = new Set(['gather', 'build', 'tunnel', 'farm', 'goto', 'explore', 'sleep', 'craft'])

/** 校验并规整一个计划；坏步骤直接丢掉，不让脏数据进执行器。 */
export function createPlan(steps, { now = Date.now(), source = 'brain' } = {}) {
  const clean = []
  for (const raw of Array.isArray(steps) ? steps : []) {
    if (!raw || typeof raw !== 'object') continue
    const kind = String(raw.kind || '')
    if (!STEP_KINDS.has(kind)) continue
    const step = { kind, note: String(raw.note || '').slice(0, 60), done: false, failures: 0 }
    if (kind === 'gather') {
      const block = String(raw.block || '')
      if (!block) continue
      step.block = block
      step.count = Math.max(1, Math.min(256, Number(raw.count) || 16))
    } else if (kind === 'build') {
      const block = String(raw.block || '')
      if (!block) continue
      step.block = block
      step.x = Math.round(Number(raw.x) || 0)
      step.y = Math.round(Number(raw.y) || 0)
      step.z = Math.round(Number(raw.z) || 0)
      step.w = Math.max(1, Math.min(16, Number(raw.w) || 5))
      step.d = Math.max(1, Math.min(16, Number(raw.d) || 5))
      step.h = Math.max(1, Math.min(8, Number(raw.h) || 4))
    } else if (kind === 'tunnel' || kind === 'goto' || kind === 'explore') {
      step.x = Math.round(Number(raw.x) || 0)
      step.y = Math.round(Number(raw.y) || 0)
      step.z = Math.round(Number(raw.z) || 0)
    } else if (kind === 'farm') {
      step.crop = String(raw.crop || 'wheat')
      step.x = Math.round(Number(raw.x) || 0)
      step.y = Math.round(Number(raw.y) || 0)
      step.z = Math.round(Number(raw.z) || 0)
      step.count = Math.max(1, Math.min(64, Number(raw.count) || 8))
    } else if (kind === 'craft') {
      step.item = String(raw.item || '')
      if (!step.item) continue
      step.count = Math.max(1, Math.min(64, Number(raw.count) || 1))
    }
    if (clean.length >= MAX_STEPS) break
    clean.push(step)
  }
  if (!clean.length) return null
  return { steps: clean, createdAt: now, source, cursor: 0 }
}

/** 下一个还没做的步骤（越界返回 null）。 */
export function nextStep(plan) {
  if (!plan || !Array.isArray(plan.steps)) return null
  for (let i = 0; i < plan.steps.length; i++) {
    if (!plan.steps[i].done) return { index: i, step: plan.steps[i] }
  }
  return null
}

/** 标记某步完成；计划做完了返回 {done:true}。 */
export function markDone(plan, index) {
  if (!plan || !Array.isArray(plan.steps) || !plan.steps[index]) return plan
  plan.steps[index].done = true
  plan.cursor = index + 1
  return plan
}

/**
 * 某步失败：次数没到就再试一次，到了就标记该步失败并**要求重规划**
 * （不是把整条计划作废，也不是让她站着不动）。
 */
export function markFailed(plan, index) {
  const step = plan && Array.isArray(plan.steps) ? plan.steps[index] : null
  if (!step) return { plan, retry: false, replan: false }
  step.failures = (step.failures || 0) + 1
  if (step.failures < MAX_STEP_FAILURES) return { plan, retry: true, replan: false }
  step.done = true
  step.failed = true
  return { plan, retry: false, replan: true }
}

/** 计划是否已经全部结束（做完或放弃）。 */
export function planFinished(plan) {
  if (!plan || !Array.isArray(plan.steps) || !plan.steps.length) return true
  return plan.steps.every((step) => step.done)
}

/** 给卡片用的一行摘要：「计划 2/4：砍木头 → 造房子 …」。 */
export function describePlan(plan, limit = 3) {
  if (!plan || !Array.isArray(plan.steps) || !plan.steps.length) return '无计划'
  const total = plan.steps.length
  const done = plan.steps.filter((step) => step.done && !step.failed).length
  const current = nextStep(plan)
  const from = current ? plan.steps.indexOf(current.step) : total - 1
  const rest = plan.steps.slice(from, from + limit).map((step) => stepLabel(step))
  const failed = plan.steps.filter((step) => step.failed).length
  return (
    '计划 ' + done + '/' + total +
    (rest.length ? '：' + rest.join(' → ') : '') +
    (failed ? '（放弃 ' + failed + ' 步）' : '')
  )
}

export function stepLabel(step) {
  if (!step) return '?'
  if (step.kind === 'gather') return '采 ' + step.block + '×' + step.count
  if (step.kind === 'build') return '盖 ' + step.block + ' 小屋'
  if (step.kind === 'tunnel') return '挖通道到 ' + step.x + ',' + step.y + ',' + step.z
  if (step.kind === 'explore') return '去 ' + step.x + ',' + step.z + ' 看看'
  if (step.kind === 'goto') return '走到 ' + step.x + ',' + step.y + ',' + step.z
  if (step.kind === 'farm') return '种 ' + step.crop + '×' + step.count
  if (step.kind === 'craft') return '做 ' + step.item + '×' + step.count
  if (step.kind === 'sleep') return '睡觉'
  return step.kind
}
