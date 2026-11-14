// 背包满了怎么办：把不值钱的存进箱子。
//
// 为什么需要：mineflayer 的 collectBlock 在背包满时会先去找箱子腾地方，而服务器
// 上没配 chestLocations，于是直接抛 `There are no defined chest locations!`——
// 2026-11-14 她背着 36/36 格（5 组圆石）去挖铁矿，每 16 秒失败一次。

/**
 * 这些是"重、常见、丢了不心疼"的方块/掉落物。
 *
 * 判据是"再挖就有"：圆石、土、砂砾、深板岩这类满地都是；腐肉/线/骨头是打怪
 * 顺手掉的。工具、食物、矿石、木头、火把一概不算垃圾——宁可背包满也不能把
 * 镐子或面包存进箱子。
 */
const JUNK = new RegExp(
  '^(' +
    [
      'cobblestone',
      'cobbled_deepslate',
      'deepslate',
      'tuff',
      'dirt',
      'grass_block',
      'gravel',
      'sand',
      'red_sand',
      'andesite',
      'diorite',
      'granite',
      'stone',
      'netherrack',
      'basalt',
      'blackstone',
      'rotten_flesh',
      'bone',
      'string',
      'spider_eye',
      'poisonous_potato',
      'arrow',
      'stick',
    ].join('|') +
    ')$',
)

export function isJunkItem(name) {
  const plain = String(name || '').replace(/^minecraft:/, '')
  return JUNK.test(plain)
}

/**
 * 从背包里挑出该存起来的堆。
 *
 * `keep` 是每种垃圾**留几组**：留一组圆石当建材/垫脚用，其余全存——她那 5 组
 * 圆石占着的正是挖矿要用的格子。按"堆"算而不是按"个数"算，因为背包是按格
 * 占位的，62 块圆石和 1 块圆石一样只占一格。
 */
export function pickJunk(items, { keep = 1 } = {}) {
  const list = Array.isArray(items) ? items : []
  const kept = new Map()
  const out = []
  for (const item of list) {
    if (!item || !isJunkItem(item.name)) continue
    const name = String(item.name).replace(/^minecraft:/, '')
    const already = kept.get(name) || 0
    if (already < Number(keep)) {
      kept.set(name, already + 1)
      continue
    }
    out.push(item)
  }
  return out
}
