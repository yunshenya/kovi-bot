// 打不打：血、距离、黑名单三条规则。
//
// 跑法：node deploy/mc-agent/test/combat_test.mjs
import {
  BLACKLIST_MS,
  BLACKLIST_MS_LONG,
  IGNORE,
  activeBlacklist,
  decideCombat,
  noteAttackFailure,
  shouldReflexAttack,
  shouldReflexFlee,
  isRangedHostile,
  isThreatened,
  shouldFleeRanged,
} from '../combat.js'

let failed = 0
function check(name, ok, detail) {
  if (ok) console.log(`  ok   ${name}`)
  else {
    failed++
    console.log(`  FAIL ${name}${detail ? ' :: ' + detail : ''}`)
  }
}

// 线上现场：蜘蛛 5–6 格外，血满 —— 旧逻辑每轮都 attack，然后 go-near 超时
check(
  '血满、蜘蛛 5 格外 → 不追',
  decideCombat({ hp: 20, distance: 5, kind: 'Hostile mobs', now: 0 }) === IGNORE,
)
check(
  '血满、怪贴脸 2 格 → 打',
  decideCombat({ hp: 20, distance: 2, kind: 'Hostile mobs', now: 0 }) === 'engage',
)
check(
  '血满、怪 3 格 → 打（追得着）',
  decideCombat({ hp: 20, distance: 3, kind: 'Hostile mobs', now: 0 }) === 'engage',
)
check(
  '血满、4 格外但它正在追她 → 迎上去',
  decideCombat({ hp: 20, distance: 4, kind: 'Hostile mobs', targeted: true, now: 0 }) === 'engage',
)
check(
  '血满、4 格外且没追她 → 无视',
  decideCombat({ hp: 20, distance: 4, kind: 'Hostile mobs', targeted: false, now: 0 }) === IGNORE,
)

// 血量分档
check('血 6 → 先跑', decideCombat({ hp: 6, distance: 1, kind: 'Hostile mobs', now: 0 }) === 'flee')
check('血 10、怪 3 格 → 跑（不满血只打贴脸的）', decideCombat({ hp: 10, distance: 3, kind: 'Hostile mobs', now: 0 }) === 'flee')
check('血 10、怪 2 格 → 打', decideCombat({ hp: 10, distance: 2, kind: 'Hostile mobs', now: 0 }) === 'engage')
check('血 12 → 正常判定', decideCombat({ hp: 12, distance: 3, kind: 'Hostile mobs', now: 0 }) === 'engage')

// 黑名单：刚打不动的目标先放着
const now = 1_000_000
check(
  '黑名单内 → 无视（哪怕贴脸）',
  decideCombat({ hp: 20, distance: 1, kind: 'Hostile mobs', blacklistedUntil: now + 1000, now }) === IGNORE,
)
check(
  '黑名单过期 → 正常判定',
  decideCombat({ hp: 20, distance: 1, kind: 'Hostile mobs', blacklistedUntil: now - 1, now }) === 'engage',
)

// 失败计数：一次 60 秒，两次 3 分钟
const blacklist = new Map()
const first = noteAttackFailure(blacklist, 'spider', now)
check('第一次失败封 60 秒', first.until === now + BLACKLIST_MS && first.attempts === 1, JSON.stringify(first))
const second = noteAttackFailure(blacklist, 'spider', now + 1000)
check(
  '第二次失败封 3 分钟',
  second.until === now + 1000 + BLACKLIST_MS_LONG && second.attempts === 2,
  JSON.stringify(second),
)
check('不同目标互不影响', noteAttackFailure(blacklist, 'zombie', now).attempts === 1)

// 过期清理
const cleaning = new Map([
  ['a', { until: now - 1, attempts: 1 }],
  ['b', { until: now + 5000, attempts: 1 }],
])
activeBlacklist(cleaning, now)
check('过期条目被清掉', !cleaning.has('a') && cleaning.has('b'), JSON.stringify([...cleaning.keys()]))

// reflex：只贴脸打，并且血不能太低
check('reflex：血满贴脸才打', shouldReflexAttack({ hp: 20, distance: 2 }) === true)
check('reflex：5 格外的怪不动手', shouldReflexAttack({ hp: 20, distance: 5 }) === false)
check('reflex：血 8 不动手', shouldReflexAttack({ hp: 8, distance: 2 }) === false)

// 空手：一拳 1 点，僵尸 20 点血、每 1.5 秒敲她 3–4 点 —— 空手对打必输
check('reflex：空手血满也不打', shouldReflexAttack({ hp: 20, distance: 2, armed: false }) === false)
check('reflex：空手血 18 也不打', shouldReflexAttack({ hp: 18, distance: 1.5, armed: false }) === false)
check('reflex：默认算带武器（老行为不变）', shouldReflexAttack({ hp: 20, distance: 2 }) === true)

// 逃不逃：带武器时血 ≤6 才跑，空手时门槛抬到 16
check('逃：带武器血 5 贴脸 → 跑', shouldReflexFlee({ hp: 5, distance: 3 }) === true)
check('逃：带武器血 12 贴脸 → 不跑（还能打）', shouldReflexFlee({ hp: 12, distance: 3 }) === false)
check('逃：空手血 14 → 跑', shouldReflexFlee({ hp: 14, distance: 3, armed: false }) === true)
check('逃：空手血 16 → 跑（门槛含等号）', shouldReflexFlee({ hp: 16, distance: 3, armed: false }) === true)
check('逃：空手血 18 → 不跑', shouldReflexFlee({ hp: 18, distance: 3, armed: false }) === false)
check('逃：怪在 8 格外的不用跑', shouldReflexFlee({ hp: 5, distance: 8, armed: false }) === false)
check('逃：血量非法不误判', shouldReflexFlee({ hp: NaN, distance: 3 }) === false)

// 远程怪：骷髅 16 格就能放箭，而近战判定只看 8 格
check('骷髅算远程', isRangedHostile('skeleton') === true)
check('带命名空间也认', isRangedHostile('minecraft:stray') === true)
check('僵尸不是远程', isRangedHostile('zombie') === false)
check('空名字不崩', isRangedHostile('') === false && isRangedHostile(null) === false)
check('被骷髅 14 格瞄着、血 16 → 先躲', shouldFleeRanged({ hp: 16, distance: 14, ranged: true }) === true)
check('血 18 还能扛', shouldFleeRanged({ hp: 18, distance: 14, ranged: true }) === false)
check('20 格外不用躲', shouldFleeRanged({ hp: 8, distance: 20, ranged: true }) === false)
check('近战怪不走这条', shouldFleeRanged({ hp: 8, distance: 3, ranged: false }) === false)

// 打断判定：贴脸近战、或被远程怪瞄着且血不多 —— 都该打断正在做的事
check('僵尸贴到 2.7 格 → 算威胁', isThreatened({ hp: 20, meleeDistance: 2.7 }) === true)
check('怪在 5 格外、血满 → 不算威胁', isThreatened({ hp: 20, meleeDistance: 5 }) === false)
check('骷髅 14 格、血 16 → 算威胁', isThreatened({ hp: 16, shooterDistance: 14 }) === true)
check('骷髅 14 格、血 18 → 可以继续干活', isThreatened({ hp: 18, shooterDistance: 14 }) === false)
check('骷髅 20 格 → 够不着', isThreatened({ hp: 8, shooterDistance: 20 }) === false)
check('身边没怪 → 不算威胁', isThreatened({ hp: 20 }) === false)

console.log(failed === 0 ? '\ncombat.js: 全部通过' : `\ncombat.js: ${failed} 条失败`)
process.exit(failed === 0 ? 0 : 1)
