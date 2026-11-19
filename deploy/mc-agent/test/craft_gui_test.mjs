// 工作台手动合成的放料计划（纯计算部分）。
//
// 跑法：node deploy/mc-agent/test/craft_gui_test.mjs
import {
  GRID_SLOTS,
  INVENTORY_START,
  OUTPUT_SLOT,
  dirtyGridSlots,
  findSourceSlot,
  missingIngredients,
  recipeGrid,
} from '../craft_gui.js'

let failed = 0
function check(name, ok, detail) {
  if (ok) console.log(`  ok   ${name}`)
  else {
    failed++
    console.log(`  FAIL ${name}${detail ? ' :: ' + detail : ''}`)
  }
}

const PLANKS = { id: 40, count: 1 }
const STICK = { id: 879, count: 1 }
// 木镐：三块木板在上、两根木棍在中下
const PICKAXE = {
  inShape: [
    [PLANKS, PLANKS, PLANKS],
    [null, STICK, null],
    [null, STICK, null],
  ],
}

// prismarine-recipe 的空格是 { id: -1 }，不是 null（真实线上 dump）
const PICKAXE_ONLINE = {
  inShape: [
    [PLANKS, PLANKS, PLANKS],
    [{ id: -1 }, STICK, { id: -1 }],
    [{ id: -1 }, STICK, { id: -1 }],
  ],
}
check('id:-1 的空格不算材料（线上真实形状）', recipeGrid(PICKAXE_ONLINE).length === 5)
check('空窗口对线上形状只要求 5 处料', missingIngredients(PICKAXE_ONLINE, new Array(46).fill(null)).length === 5)

const grid = recipeGrid(PICKAXE)
check('九宫格按行优先落在 1..9', grid.length === 5 && grid[0].slot === 1 && grid[2].slot === 3 && grid[3].slot === 5 && grid[4].slot === 8)
check('空格不会生成动作', grid.every((cell) => cell.slot !== 2 || cell.id === PLANKS.id))
check('没有 inShape 时返回空', recipeGrid({}).length === 0 && recipeGrid(null).length === 0)
check('槽位常量没被改动', OUTPUT_SLOT === 0 && GRID_SLOTS.length === 9 && INVENTORY_START === 10)

const empty = new Array(46).fill(null)
check('空窗口：缺 5 处料', missingIngredients(PICKAXE, empty).length === 5)
const half = empty.slice()
half[1] = { type: PLANKS.id, count: 1 }
check('已经放好一格就不再要求', missingIngredients(PICKAXE, half).length === 4)
const enough = empty.slice()
enough[1] = { type: PLANKS.id, count: 1 }
enough[2] = { type: PLANKS.id, count: 1 }
enough[3] = { type: PLANKS.id, count: 1 }
enough[5] = { type: STICK.id, count: 1 }
enough[8] = { type: STICK.id, count: 1 }
check('料齐了就没有缺口', missingIngredients(PICKAXE, enough).length === 0)

const inv = new Array(46).fill(null)
inv[40] = { type: PLANKS.id, count: 8 }
inv[12] = { type: STICK.id, count: 4 }
check('从背包里找得到木板', findSourceSlot(inv, PLANKS.id) === 40)
check('从背包里找得到木棍', findSourceSlot(inv, STICK.id) === 12)
check('找不到返回 -1', findSourceSlot(inv, 999) === -1)
check('不会把合成格当材料来源', findSourceSlot([{ type: PLANKS.id, count: 1 }], PLANKS.id) === -1)

const dirty = empty.slice()
dirty[3] = { type: PLANKS.id, count: 2 }
dirty[7] = { type: STICK.id, count: 1 }
check('残料槽位会被列出来', dirtyGridSlots(dirty).length === 2)
check('干净窗口没有残料', dirtyGridSlots(empty).length === 0)

console.log(failed === 0 ? '\ncraft_gui.js: 全部通过' : `\ncraft_gui.js: ${failed} 条失败`)
process.exit(failed === 0 ? 0 : 1)
