// 工作台（3×3）合成的手动点击计划。
//
// 为什么需要：mineflayer 的 `bot.craft` 在这套版本上"假成功"——窗口能开
// （minecraft:crafting / 46 格）、配方和材料都齐，它返回时不报错也不产出。
// 1×1（木板）和 2×2（木棍）走的是背包合成格，一直正常，所以只给 3×3 这条路
// 自己摆料、自己取货。
//
// 槽位约定（minecraft:crafting 窗口）：0 = 产物，1..9 = 九宫格（行优先），
// 之后是玩家背包。这里只做纯计算，点击留给 agent.js。

export const OUTPUT_SLOT = 0
export const GRID_SLOTS = [1, 2, 3, 4, 5, 6, 7, 8, 9]
/** 合成窗口里玩家背包的起始槽位（0 产物 + 9 格 = 10）。 */
export const INVENTORY_START = 10

/**
 * 配方 → 九宫格里每一格要放什么：`[{ slot, id, count }]`，行优先。
 * `inShape` 是 prismarine-recipe 给的行列数组（空格是 null）。
 */
export function recipeGrid(recipe) {
  const shape = recipe && Array.isArray(recipe.inShape) ? recipe.inShape : null
  if (!shape) return []
  const out = []
  for (let y = 0; y < shape.length; y++) {
    const row = Array.isArray(shape[y]) ? shape[y] : []
    for (let x = 0; x < row.length; x++) {
      const cell = row[x]
      // 空格在 prismarine-recipe 里是 `id: -1`（不是 null）：
      // mineflayer 自己没跳过它，点空格时等于什么都没放，产物于是永远是空的
      // ——这就是 3×3 "假成功"的根因。
      if (!cell || !(Number(cell.id) >= 0)) continue
      out.push({ slot: 1 + y * 3 + x, id: cell.id, count: Number(cell.count) || 1 })
    }
  }
  return out
}

/**
 * 还差什么：对着当前窗口槽位算每一格缺多少、以及从背包哪一格拿。
 * `slots` 是 `window.slots`（下标即槽位，空格/null 表示空）。
 */
export function missingIngredients(recipe, slots) {
  const list = Array.isArray(slots) ? slots : []
  const missing = []
  for (const cell of recipeGrid(recipe)) {
    const here = list[cell.slot]
    const have = here && here.type === cell.id ? here.count : 0
    if (have >= cell.count) continue
    missing.push({ slot: cell.slot, id: cell.id, need: cell.count - have })
  }
  return missing
}

/** 背包里第一个有这种物品的槽位；找不到返回 -1。 */
export function findSourceSlot(slots, id, from = INVENTORY_START) {
  const list = Array.isArray(slots) ? slots : []
  for (let index = from; index < list.length; index++) {
    const item = list[index]
    if (item && item.type === id) return index
  }
  return -1
}

/** 九宫格里留着的东西（上一次合成失败会留下残料）：要清掉的槽位。 */
export function dirtyGridSlots(slots) {
  const list = Array.isArray(slots) ? slots : []
  return GRID_SLOTS.filter((slot) => Boolean(list[slot]))
}
