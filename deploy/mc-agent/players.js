// 在线玩家 vs 视野内玩家：这两件事以前被混成一个数组，于是"服务器上有几个人"永远
// 只报视野里的那几个（实测：服务器 list 说 2 人，她看到的是空数组）。
//
// 这里只做纯计算，方便单测：输入是 Tab 列表的条目（有没有实体、距离多少），
// 输出是 { online, nearby } 两份，语义分开。
export function summarisePlayers(entries, selfName = '') {
  const list = (entries || []).filter((entry) => entry && typeof entry.name === 'string' && entry.name)
  const names = list.map((entry) => entry.name).sort()
  const nearby = list
    .filter(
      (entry) =>
        entry.hasEntity &&
        entry.name !== selfName &&
        Number.isFinite(entry.distance),
    )
    .map((entry) => ({ name: entry.name, distance: Math.round(entry.distance) }))
    .sort((a, b) => a.distance - b.distance || a.name.localeCompare(b.name))
  return {
    // 和服务器 `list` 口径一致：含她自己
    online: {
      count: names.length,
      names,
      others: names.filter((name) => name !== selfName).length,
    },
    nearby,
  }
}
