// 吃哪一口：由 minecraft-data 的食物表决定，不再手写白名单。
//
// 2026-11-19 线上：她 food=0、health=1，背包里 57 块腐肉，却从 11-18 死过一次之后
// 再没回过血。根因是自动进食只认一份硬编码清单（面包/熟肉/苹果…），腐肉和生土豆
// 都不在里面——于是"有吃的"和"吃得下"是两回事，她永远是饿的。

/** 这个物品能不能吃：看注册表的 foodPoints，别再看名字。 */
export function isEdible(name, foodsByName) {
  const table = foodsByName || {}
  const clean = String(name || '').replace(/^minecraft:/, '')
  const food = table[clean]
  return Boolean(food) && Number(food.foodPoints) > 0
}

/**
 * 背包里最该吃的那一个：饱食度高的先吃；同分取堆得多的（少占格子）。
 * `foodsByName` 传 `bot.registry.foodsByName`，这里不碰 bot，方便单测。
 */
export function pickFood(items, foodsByName) {
  const table = foodsByName || {}
  let best = null
  for (const item of items || []) {
    if (!item || !isEdible(item.name, table)) continue
    const clean = String(item.name).replace(/^minecraft:/, '')
    const points = Number(table[clean].foodPoints) || 0
    const count = Number(item.count) || 1
    if (
      !best ||
      points > best.points ||
      (points === best.points && count > best.count)
    ) {
      best = { item, points, count }
    }
  }
  return best ? best.item : null
}
