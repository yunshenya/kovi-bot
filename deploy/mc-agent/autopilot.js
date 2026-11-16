// 自选目标：没人喊她的时候，她自己决定该干什么。
//
// 为什么不用 LLM 每 30 秒想一次：那既贵又抖。真正"一直在忙"靠的是这一层**确定性
// 规则**，LLM 只在"要计划 / 卡住了 / 有人说话"时介入。这样 120 次/小时的预算
// 才花在需要推理的地方。
//
// 输入只读 summary() 里已经有的东西，输出是 goal 的形状（和 mc_bot_goal 一致）。

const WOOD = ['oak_log', 'spruce_log', 'birch_log', 'jungle_log', 'acacia_log', 'dark_oak_log', 'mangrove_log', 'cherry_log']
const PLANKS = ['oak_planks', 'spruce_planks', 'birch_planks', 'jungle_planks', 'acacia_planks', 'dark_oak_planks', 'mangrove_planks', 'cherry_planks']
const FOOD = ['bread', 'cooked_beef', 'cooked_porkchop', 'apple', 'carrot', 'baked_potato', 'cooked_chicken']

function countOf(inventory, names) {
  let total = 0
  for (const item of inventory || []) {
    if (names.includes(String(item.name || '').replace(/^minecraft:/, ''))) total += Number(item.count) || 0
  }
  return total
}

/**
 * 挑下一个自主动作。返回 null 表示"没什么可做的，安静待着"。
 *
 * @param {object} p
 * @param {object} p.state  summary() 的结果（inventory / timeOfDay / health / food / goal / plan）
 * @param {number} [p.seed] 用来挑方向；默认随机
 */
export function chooseIdleGoal({ state, seed } = {}) {
  const s = state || {}
  if (s.goal || (s.plan && s.plan.steps && s.plan.steps.some((step) => !step.done))) return null
  const inventory = s.inventory || []
  const hp = Number(s.health) || 20
  const food = Number(s.food) || 20
  const night = Number(s.timeOfDay) >= 13000 && Number(s.timeOfDay) < 23000
  const wood = countOf(inventory, WOOD)
  // 只认"地上摆着的床"（nearbyFacilities 报 'bed'）。背包里带着床不算——
  // 执行器的 sleep 只找已放置的床，带着床就决定睡必然失败（实测「附近 16 格没有床」）。
  const hasBed = (s.nearby || []).includes('bed')

  // 天黑又没活干：有床就去睡（活着比多砍两棵树重要）
  if (night && hasBed && hp > 6) {
    return { kind: 'sleep', note: '天黑了，先去睡一觉' }
  }
  // 手里没武器：材料够就做一把木剑。空手跟僵尸换血是必输的——2026-11-13~16 的
  // 365 次死亡里 180 次最后一个动作是空手 reflex_fight。
  // 只做"现在就能做完"的那一步：木板/木棍不齐就不在这里绕，交给下面的攒建材、
  // 弄吃的这些正经活（否则这条规则会把所有别的目标都顶掉）。
  const hasWeapon = inventory.some((item) =>
    /_(sword|axe)$/.test(String(item && item.name ? item.name : '').replace(/^minecraft:/, '')),
  )
  if (hp > 6 && !hasWeapon && countOf(inventory, PLANKS) >= 2 && countOf(inventory, ['stick']) >= 1) {
    return { kind: 'craft', item: 'wooden_sword', count: 1, note: '手上没武器，先做把木剑' }
  }
  // 空手：先攒建材，这是所有建造的前提。
  // 一次只要 6 个：做完就能立刻换花样（实测一次要 16 个的话，10 分钟只有 4 个动作，
  // 看起来像"卡住了一样不动"）。
  if (wood < 16) {
    return { kind: 'gather', block: 'oak_log', count: 6, note: '木头不够，先攒点建材' }
  }
  // 饿了：找吃的（背包里有就直接吃，靠 reflex；这里只负责打猎/采摘）
  if (food <= 8) {
    return { kind: 'gather', block: 'wheat', count: 8, note: '饿了，先弄点吃的' }
  }
  // 有煤没火把：夜里太危险
  if (countOf(inventory, ['torch']) < 8 && countOf(inventory, ['coal', 'charcoal']) >= 1) {
    return { kind: 'craft', item: 'torch', count: 8, note: '做点火把，晚上照路' }
  }
  // 什么都不缺：出去转转（探索也算"在玩"）
  const dirs = [
    { dx: 0, dz: -1, name: '北' },
    { dx: 1, dz: 0, name: '东' },
    { dx: 0, dz: 1, name: '南' },
    { dx: -1, dz: 0, name: '西' },
  ]
  const pick = Number.isFinite(seed) ? Math.abs(Math.trunc(seed)) % dirs.length : Math.floor(Math.random() * dirs.length)
  const dir = dirs[pick]
  return {
    kind: 'explore',
    direction: dir.name,
    distance: 40,
    note: '闲着也是闲着，去' + dir.name + '边逛逛',
  }
}

/**
 * 这一轮该不该先用 mc_bot_plan 拆步骤。
 *
 * 实测：光在卡片里写"多步的活先立计划"没用，20 分钟一次 mc_bot_plan 都没被调用。
 * 所以把判据收紧成"她手上正干着多步的活"或"主人刚说了造/建/挖"，命中就顶到卡片最前面。
 */
const MULTI_STEP_KINDS = new Set(['build', 'tunnel', 'farm'])
const MULTI_STEP_WORDS = /(造|盖|建|挖条|挖个|开片|农田|房子|小屋|矿道|基地)/

export function planHint(state) {
  const s = state || {}
  const goal = s.goal || null
  if (goal && MULTI_STEP_KINDS.has(String(goal.kind || ''))) {
    return '这轮是多步任务（' + goal.kind + '）：先用 mc_bot_plan 拆 3–6 步交给执行器，别一步一个 goal 硬推。'
  }
  const lastOwnerSays = (s.recentChat || [])
    .slice(-3)
    .map((row) => String(row && row.message ? row.message : ''))
    .join(' ')
  if (lastOwnerSays && MULTI_STEP_WORDS.test(lastOwnerSays) && !s.plan) {
    return '主人这句话像是多步的活：先用 mc_bot_plan 拆步骤（3–6 步），再开始动手。'
  }
  return null
}

/** 自选动作 → 目标（探索没有现成的 goal 类型，落成"走到某个点"）。 */
export function goalFromIdleChoice(choice, position) {
  if (!choice) return null
  if (choice.kind === 'explore') {
    if (!position) return null
    const dirs = { 北: [0, -1], 东: [1, 0], 南: [0, 1], 西: [-1, 0] }
    const [dx, dz] = dirs[choice.direction] || [0, -1]
    return {
      kind: 'explore',
      x: Math.round(position.x) + dx * (choice.distance || 40),
      y: Math.round(position.y),
      z: Math.round(position.z) + dz * (choice.distance || 40),
      note: choice.note,
    }
  }
  if (choice.kind === 'sleep') return { kind: 'sleep', note: choice.note }
  if (choice.kind === 'gather') return { kind: 'gather', block: choice.block, count: choice.count, done: 0, note: choice.note }
  if (choice.kind === 'craft') return { kind: 'craft', item: choice.item, count: choice.count, note: choice.note }
  return null
}
