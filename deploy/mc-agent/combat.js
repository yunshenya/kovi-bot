// 打不打：把"要不要动手"从动作代码里抽出来，能单测。
//
// 线上症状是"自主循环一直卡在打蜘蛛"：血还满着，蜘蛛在 5–6 格外，
// 脑子每轮都让它 attack，attack 又要先走过去（go-near 20 秒超时），
// 走过去的路还和别的动作抢寻路。结果就是原地打转、目标一直失败。
export const ENGAGE = 'engage'
export const FLEE = 'flee'
export const IGNORE = 'ignore'

/** 打不动的目标先放一会儿，别每轮都去撞同一堵墙。 */
export const BLACKLIST_MS = 60_000
export const BLACKLIST_MS_LONG = 180_000

/**
 * @param {object} p
 * @param {number} p.hp            当前血量（0–20）
 * @param {number} p.distance      与目标的距离（格）
 * @param {string} [p.kind]        目标类型（Hostile mobs / Player…）
 * @param {boolean} [p.targeted]   它是不是正在追她
 * @param {number} [p.blacklistedUntil] 之前打不动，封到什么时候（毫秒时间戳）
 * @param {number} p.now           现在
 */
export function decideCombat({ hp, distance, kind, targeted = false, blacklistedUntil = 0, now = 0 }) {
  if (blacklistedUntil && now < blacklistedUntil) return IGNORE
  // 血太少：先拉开距离，活着比打赢重要
  if (hp <= 6) return FLEE
  // 血不满：只打贴脸的（≤2 格），不为了一只远处的怪把路走歪
  if (hp < 12) return distance <= 2 ? ENGAGE : FLEE
  // 血够：只在追得着的范围内动手
  if (distance <= 3) return ENGAGE
  // 它主动追到 4 格内、而且是敌对生物，才值得迎上去
  if (targeted && distance <= 4 && kind === 'Hostile mobs') return ENGAGE
  return IGNORE
}

/**
 * 会远程打的敌对生物。它们能在十几格外放箭，而 reflex 只扫 8 格内的怪——
 * 2026-11-16 她血从 20 掉到 4 却一直「站着不动」，就是被视野外十几格的骷髅
 * 当靶子射，近战判定完全没看见。
 */
export const RANGED_HOSTILES = new Set(['skeleton', 'stray', 'bogged', 'pillager', 'blaze', 'witch'])

export function isRangedHostile(name) {
  return RANGED_HOSTILES.has(String(name || '').replace(/^minecraft:/, ''))
}

/** 被远程怪盯上、血又不多：先离开这条射线。 */
export function shouldFleeRanged({ hp, distance, ranged = false, maxDistance = 16, fleeHp = 16 }) {
  if (!ranged) return false
  if (!Number.isFinite(hp) || !Number.isFinite(distance)) return false
  return hp <= fleeHp && distance <= maxDistance
}

/**
 * 现在算不算"被威胁"，威胁时应该打断正在进行的动作。
 *
 * 为什么单拎出来：reflex 以前是 `busy > 0 && health > 8` 就直接 return，于是她
 * 一边寻路/砍树一边被僵尸贴着打、全程不还手也不跑。2026-11-16 的三次死亡里，
 * 有两次僵尸已经贴到 0.9 / 2.7 格。
 */
export function isThreatened({
  hp,
  meleeDistance = Infinity,
  shooterDistance = Infinity,
  meleeRange = 3,
  shooterRange = 16,
  shooterHp = 16,
}) {
  if (Number.isFinite(meleeDistance) && meleeDistance <= meleeRange) return true
  return Number.isFinite(shooterDistance) && hp <= shooterHp && shooterDistance <= shooterRange
}

/**
 * 自动反击（reflex）：贴脸才打，不追。
 *
 * `armed` 是"手里有没有剑/斧"。空手打僵尸是必死的：一拳 1 点伤害、僵尸 20 点血，
 * 而它每 1.5 秒敲她 3–4 点。2026-11-14 到 16 的 365 次死亡里有 180 次，最后一个
 * 动作就是空手 `reflex_fight`。
 */
export function shouldReflexAttack({ hp, distance, armed = true, maxDistance = 2.6, minHp = 10 }) {
  if (!armed) return false
  return hp >= minHp && distance <= maxDistance
}

/**
 * 该不该掉头跑。
 *
 * 有武器时只在血 ≤6 的时候跑（还能打就打完）；空手时门槛抬到 16：她 20 点血，
 * 空手跟僵尸换血几乎必输，早点拉距离才有活路。
 */
export function shouldReflexFlee({ hp, distance, armed = true, maxDistance = 5, fleeHp = 6, unarmedFleeHp = 16 }) {
  if (!Number.isFinite(hp) || !Number.isFinite(distance)) return false
  if (distance > maxDistance) return false
  return hp <= (armed ? fleeHp : unarmedFleeHp)
}

/**
 * 打不动的目标记一笔。一次失败封 60 秒，两次封 3 分钟——
 * 不然"走过去→超时→再走过去"会自己循环到天亮。
 */
export function noteAttackFailure(blacklist, target, now, longAfter = 2) {
  const prev = blacklist.get(target)
  const attempts = (prev && prev.attempts ? prev.attempts : 0) + 1
  const until = now + (attempts >= longAfter ? BLACKLIST_MS_LONG : BLACKLIST_MS)
  blacklist.set(target, { until, attempts })
  return blacklist.get(target)
}

/** 黑名单里还在生效的目标（顺便清掉过期的）。 */
export function activeBlacklist(blacklist, now) {
  for (const [target, entry] of blacklist) {
    if (!entry || entry.until <= now) blacklist.delete(target)
  }
  return blacklist
}
