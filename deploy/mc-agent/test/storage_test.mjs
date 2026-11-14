// 背包满时怎么挑要存起来的东西。
//
// 跑法：node deploy/mc-agent/test/storage_test.mjs
import { isJunkItem, pickJunk } from '../storage.js'

let failed = 0
function check(name, ok, detail) {
  if (ok) console.log(`  ok   ${name}`)
  else {
    failed++
    console.log(`  FAIL ${name}${detail ? ' :: ' + detail : ''}`)
  }
}

// 垃圾：再挖就有的方块、打怪掉的多余物
check('圆石是垃圾', isJunkItem('cobblestone') === true)
check('带命名空间也算', isJunkItem('minecraft:cobblestone') === true)
check('深板岩是垃圾', isJunkItem('deepslate') === true)
check('腐肉是垃圾', isJunkItem('rotten_flesh') === true)

// 不是垃圾：工具、食物、建材、矿石、木头、火把
check('镐子不是垃圾', isJunkItem('iron_pickaxe') === false, '把工具存了就没法挖了')
check('面包不是垃圾', isJunkItem('bread') === false)
check('木板不是垃圾', isJunkItem('oak_planks') === false)
check('生铁不是垃圾', isJunkItem('raw_iron') === false)
check('木头不是垃圾', isJunkItem('oak_log') === false)
check('火把不是垃圾', isJunkItem('torch') === false)
check('空名字不崩', isJunkItem('') === false && isJunkItem(null) === false)

// 挑要存的堆：每种垃圾留一组，其余全存
const bag = [
  { name: 'cobblestone', count: 64 },
  { name: 'cobblestone', count: 64 },
  { name: 'cobblestone', count: 64 },
  { name: 'stone', count: 10 },
  { name: 'iron_pickaxe', count: 1 },
  { name: 'bread', count: 9 },
]
const picked = pickJunk(bag, { keep: 1 })
check('挑出来的都是垃圾', picked.every((i) => isJunkItem(i.name)), JSON.stringify(picked))
check('三组圆石只留一组', picked.filter((i) => i.name === 'cobblestone').length === 2)
check('不满一组的垃圾不动', !picked.some((i) => i.name === 'stone'), '留着一组当建材够用了')
check('工具食物一张都不许进箱子', !picked.some((i) => !isJunkItem(i.name)))
check('可以要求一组都不留', pickJunk(bag, { keep: 0 }).length === 4)
check('背包是空的也不崩', pickJunk([]).length === 0 && pickJunk(null).length === 0)

console.log(failed === 0 ? '\nstorage.js: 全部通过' : `\nstorage.js: ${failed} 条失败`)
process.exit(failed === 0 ? 0 : 1)
