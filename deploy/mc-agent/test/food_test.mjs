// 吃什么、能不能吃：由注册表食物表决定，不再手写白名单。
//
// 跑法：node deploy/mc-agent/test/food_test.mjs
import { isEdible, pickFood } from '../food.js'

let failed = 0
function check(name, ok, detail) {
  if (ok) console.log(`  ok   ${name}`)
  else {
    failed++
    console.log(`  FAIL ${name}${detail ? ' :: ' + detail : ''}`)
  }
}

// 线上真实数据（minecraft-data 1.21.4 的子集）
const FOODS = {
  rotten_flesh: { foodPoints: 4, saturation: 0.8 },
  potato: { foodPoints: 1, saturation: 0.6 },
  bread: { foodPoints: 5, saturation: 6 },
  cooked_beef: { foodPoints: 8, saturation: 12.8 },
  golden_apple: { foodPoints: 4, saturation: 9.6 },
  oak_log: { foodPoints: 0 },
}

check('腐肉能吃（旧白名单漏了它，她才饿了整整一天）', isEdible('rotten_flesh', FOODS) === true)
check('生土豆能吃', isEdible('potato', FOODS) === true)
check('原木不能吃', isEdible('oak_log', FOODS) === false)
check('不在表里的东西不能吃', isEdible('diamond', FOODS) === false)
check('带 minecraft: 前缀也认', isEdible('minecraft:rotten_flesh', FOODS) === true)
check('没有食物表就当不能吃', isEdible('rotten_flesh', null) === false)

const inv = [
  { name: 'wheat_seeds', count: 17 },
  { name: 'rotten_flesh', count: 57 },
  { name: 'potato', count: 1 },
  { name: 'oak_log', count: 23 },
]
check('饿的时候会挑到腐肉', pickFood(inv, FOODS).name === 'rotten_flesh')
check('饱食度高的优先（熟牛肉压过面包）',
  pickFood([{ name: 'bread', count: 3 }, { name: 'cooked_beef', count: 1 }], FOODS).name === 'cooked_beef')
check('同分取堆得多的', pickFood([{ name: 'potato', count: 1 }, { name: 'rotten_flesh', count: 2 }], FOODS).name === 'rotten_flesh')
check('全是不能吃的 → null', pickFood([{ name: 'oak_log', count: 5 }, { name: 'wheat_seeds', count: 2 }], FOODS) === null)
check('空背包 → null', pickFood([], FOODS) === null && pickFood(null, FOODS) === null)

console.log(failed === 0 ? '\nfood.js: 全部通过' : `\nfood.js: ${failed} 条失败`)
process.exit(failed === 0 ? 0 : 1)
