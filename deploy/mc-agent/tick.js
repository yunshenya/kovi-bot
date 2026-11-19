// 单脑 Minecraft 决策的 sidecar 端：状态 diff → 情境卡 → POST /api/mc/tick。
//
// 这里**不调模型**，也不写人格。sidecar 只做四件事：读状态、拼卡、按节奏
// 打扰、记 journal；决定由 kovi-bot 里那颗脑子做（同一份会话、同一份人格与
// 记忆）。详见 deploy/mc-agent/README.md 与 docs/mc-brain.md。
//
// 三种节奏：
//   1. 事件（死亡、目标完成/失败、天亮天黑、玩家进出、掉血、新敌对、目标进度）
//      —— 状态 diff 出来的，不是固定定时；
//   2. 空闲（上次打扰超过 TICK_IDLE_SECS）；
//   3. 重试（delivered=false 且 reason=busy，15 秒后一次，不占预算）。

import fs from 'node:fs'
import { planHint } from './autopilot.js'
import path from 'node:path'

const LOG_DIR = process.env.HOME + '/.mc-agent'
const TICK_LOG = path.join(LOG_DIR, 'ticks.jsonl')

const ENABLED = process.env.BRAIN_ENABLED === '1'
const TICK_URL = (process.env.TICK_URL || '').trim()
const TICK_TOKEN = (process.env.TICK_TOKEN || '').trim()
const MAX_PER_HOUR = Math.max(1, Number(process.env.TICK_MAX_PER_HOUR || 20))
const IDLE_SECS = Math.max(60, Number(process.env.TICK_IDLE_SECS || 300))
// 两次打扰之间的最小间隔：事件再多也不连着问，否则 20 次预算十分钟就烧完。
const MIN_GAP_SECS = Math.max(30, Number(process.env.TICK_MIN_GAP_SECS || 90))

const RETRY_MS = 15_000
const MAX_RETRIES = 2
const POST_TIMEOUT_MS = 8_000
const SAMPLE_MS = 2_000

// 人味约束（需求 §九）：每 10 次 tick 最多主动开口 2 次。
const SILENCE_QUOTA = 2
const SILENCE_WINDOW = 10
// 连续这么多次 tick 都没新信息时，空闲阈值允许落在 180–300 秒之间。
const QUIET_TICKS = 3
const QUIET_IDLE_MIN = 180
const QUIET_IDLE_MAX = 300

// 触发判据
const HP_DROP = 3
const HOSTILE_NEAR = 12

const ACTION_LABELS = {
  say: '说',
  goto: '走到',
  follow: '跟',
  mine: '采',
  stop: '停下',
  goal: '目标',
  goal_step: '目标推进',
  goal_gather: '目标采集',
}

// 触发原因写进卡里（不是第 6 行）：她得知道"为什么现在被问到"，
// 但平静时卡的形状必须还是 5 行。
const REASON_LABELS = {
  'blood-loss': '刚被打掉了不少血',
  hostile: '附近来了敌对',
  'goal-progress': '目标在推进',
  dawn: '天亮了',
  dusk: '天黑了',
  players: '有人上下线',
  idle: '闲下来了',
  death: '刚刚死了',
  goal_done: '目标完成了',
  goal_failed: '目标做不动了',
  retry: '重新决定',
}

const EVENT_LABELS = {
  death: '死亡',
  goal_done: '目标完成',
  goal_failed: '目标做不动了',
  goal_new: '新目标',
  reflex_fight: '打架',
  reflex_flee: '逃命',
  kicked: '被踢下线',
  spawn: '上线',
}

function clip(text, max) {
  const value = String(text ?? '').replace(/\s+/g, ' ').trim()
  return value.length <= max ? value : value.slice(0, max - 1) + '…'
}

function toNumber(value, fallback = 0) {
  const n = Number(value)
  return Number.isFinite(n) ? n : fallback
}

/** 一天 24000 tick，0 = 06:00。 */
function clockOf(timeOfDay) {
  const tod = ((toNumber(timeOfDay) % 24000) + 24000) % 24000
  const hours = (tod / 1000 + 6) % 24
  const hh = String(Math.floor(hours)).padStart(2, '0')
  const mm = String(Math.floor((hours % 1) * 60)).padStart(2, '0')
  return hh + ':' + mm
}

function periodOf(timeOfDay) {
  const tod = ((toNumber(timeOfDay) % 24000) + 24000) % 24000
  if (tod < 1000) return '清晨'
  if (tod < 11000) return '白天'
  if (tod < 13000) return '黄昏'
  if (tod < 18000) return '夜里'
  return '深夜'
}

/** 只有「白天 ↔ 夜里」算换季，清晨黄昏不单独触发。 */
function lightOf(timeOfDay) {
  const tod = ((toNumber(timeOfDay) % 24000) + 24000) % 24000
  return tod < 13000 ? 'day' : 'night'
}

function minutesAgo(at, now) {
  const minutes = Math.max(0, Math.round((now - at) / 60000))
  if (minutes < 1) return '刚刚'
  if (minutes < 60) return minutes + ' 分钟前'
  return Math.round(minutes / 60) + ' 小时前'
}

function inventorySummary(items) {
  const stacks = (items || [])
    .map((item) => ({ name: String(item.name || ''), count: toNumber(item.count) }))
    .filter((item) => item.name && item.count > 0)
    .sort((a, b) => b.count - a.count)
  if (!stacks.length) return '空'
  const shown = stacks.slice(0, 4).map((item) => item.name + '×' + item.count)
  if (stacks.length > shown.length) shown.push('…共 ' + stacks.length + ' 种')
  return shown.join('、')
}

function playersSummary(players) {
  const list = (players || [])
    .filter((player) => player && player.name)
    .sort((a, b) => toNumber(a.distance) - toNumber(b.distance))
  if (!list.length) return '无'
  return list
    .slice(0, 4)
    .map((player) => player.name + '(' + Math.round(toNumber(player.distance)) + '格)')
    .join('、')
}

/** 在线人数一律取 tab 列表口径（含她自己），和服务器 `list` 对得上。 */
function onlineSummary(state) {
  const online = state.online || {}
  const names = Array.isArray(online.names) ? online.names : []
  const count = toNumber(online.count, names.length)
  if (!count) return '0 人'
  const others = names.filter((name) => name && name !== state.username)
  if (!others.length) return count + ' 人（只有她）'
  const shown = others.slice(0, 3).join('、') + (others.length > 3 ? ' 等' : '')
  return count + ' 人：' + shown
}

function goalSummary(goal, failures) {
  const fails = toNumber(failures)
  if (!goal) return '无目标（失败 ' + fails + ' 次）'
  const note = goal.note ? '，' + clip(goal.note, 24) : ''
  const stalled = goal.stalled ? '，已停下' : ''
  const tail = note + stalled + '（失败 ' + fails + ' 次）'
  if (goal.kind === 'build') {
    return '建造 ' + (goal.block || '?') + ' ' + toNumber(goal.placed) + '/' + toNumber(goal.total) +
      '（' + toNumber(goal.w) + '×' + toNumber(goal.d) + '×' + toNumber(goal.h) + '）' + tail
  }
  if (goal.kind === 'tunnel') {
    return '挖通道到 (' + toNumber(goal.x) + ',' + toNumber(goal.y) + ',' + toNumber(goal.z) + ')' + tail
  }
  if (goal.kind === 'farm') {
    return '种 ' + (goal.crop || '?') + ' ' + toNumber(goal.done) + '/' + toNumber(goal.total) + tail
  }
  const done = toNumber(goal.done)
  const count = toNumber(goal.count, 0)
  const progress = count > 0 ? done + '/' + count : String(done)
  return '采集 ' + (goal.block || goal.kind || '?') + ' ' + progress + tail
}

function describeAction(entry) {
  const name = String(entry.name || '')
  const detail = entry.detail || {}
  let text
  switch (name) {
    case 'say':
      text = '说「' + clip(detail.text || detail.said || '', 20) + '」'
      break
    case 'goto':
      text = '走'
      break
    case 'follow':
      text = '跟 ' + clip(detail.following || detail.player || '', 16)
      break
    case 'mine':
      text = '采 ' + clip(detail.block || (Array.isArray(detail.mined) && detail.mined[0] ? detail.mined[0].name : ''), 20)
      break
    case 'goal':
      text = detail.cleared ? '清目标' : '设目标 ' + clip(detail.block || '', 20)
      break
    case 'goal_step':
      text = '目标推进 ' + clip(detail.block || '', 16)
      break
    case 'stop':
      text = '停下'
      break
    default:
      text = ACTION_LABELS[name] || clip(name, 16)
  }
  if (entry.ok) return text
  const error = clip(detail.error || '失败', 24)
  return text + ' 失败（' + error + '）'
}

/**
 * 世界状态的一次快照。只取卡里要用、而且她真的看得到的字段。
 */
function snapshot(state, now) {
  const nearest = state.nearestHostile || null
  const goal = state.goal || null
  return {
    at: now,
    connected: Boolean(state.connected),
    hp: toNumber(state.health),
    food: toNumber(state.food),
    position: state.position || null,
    // 上下线检测用 tab 列表（在线名单）；视野内的玩家另有 state.players
    players: (
      (state.online && state.online.names) ||
      (state.players || []).map((player) => String(player.name || ''))
    )
      .filter(Boolean)
      .sort(),
    hostiles: toNumber(state.entities && state.entities.hostile),
    nearest: nearest
      ? { name: String(nearest.name || ''), distance: toNumber(nearest.distance) }
      : null,
    goalDone: goal
      ? toNumber(goal.kind === 'build' ? goal.placed : goal.done)
      : 0,
    goalBlock: goal ? String(goal.block || goal.crop || '') : '',
    timeOfDay: toNumber(state.timeOfDay),
    day: toNumber(state.day, 1),
    clock: clockOf(state.timeOfDay),
    period: periodOf(state.timeOfDay),
    light: lightOf(state.timeOfDay),
  }
}

async function postTick(card) {
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), POST_TIMEOUT_MS)
  try {
    const res = await fetch(TICK_URL, {
      method: 'POST',
      headers: {
        'content-type': 'application/json',
        authorization: 'Bearer ' + TICK_TOKEN,
        'x-mc-token': TICK_TOKEN,
      },
      body: JSON.stringify({ card }),
      signal: controller.signal,
    })
    if (!res.ok) throw new Error('http ' + res.status)
    return await res.json()
  } finally {
    clearTimeout(timer)
  }
}

/**
 * 决策引擎。
 *
 * deps:
 *   state()        → agent.js 的 summary()（同步，直接读内存）
 *   isBusy()       → 有动作正在跑时不要打扰（她在挖矿，别插话）
 *   isConnected()  → 没进服就不打扰
 */
export function createBrain(deps) {
  const enabled = ENABLED && Boolean(TICK_URL) && Boolean(TICK_TOKEN)
  const brain = {
    enabled,
    maxPerHour: MAX_PER_HOUR,
    startedAt: Date.now(),
    // 起手就当"刚打扰过"：否则进程一起来 `now - 0` 早就过了空闲窗口，
    // 每次重启（包括崩溃重连）都会立刻烧掉一格预算。
    lastAttemptAt: Date.now(),
    lastTickAt: 0,
    budget: [], // 一小时内成功投递的时间戳
    tickStarts: [], // 最近 10 次 tick 的开始时间（沉默配额窗口）
    says: [], // 她真的开口的时间戳
    actions: [], // 最近动作（带结果）
    events: [], // 最近事件
    failures: 0, // 当前目标的累计失败次数（agent.js 同步过来）
    quietStreak: 0,
    idleSecs: IDLE_SECS,
    retryAt: 0,
    retryReason: '',
    retries: 0,
    pendingReason: '',
    // 一次 sample 可能卡在 POST 上最多 8 秒；2 秒一拍会叠出好几个并发请求，
    // 而它们的 diff 基线还没更新——那就会对同一次变化连发好几张卡。
    inFlight: false,
    known: null,
    latest: null,
    latestGoal: null,
    timer: null,
    budgetWarned: false,

    observe(action, ok, detail) {
      const now = Date.now()
      const name = String(action || '')
      if (EVENT_LABELS[name]) {
        this.events.push({ at: now, label: EVENT_LABELS[name] })
        if (this.events.length > 8) this.events.shift()
        if (name === 'death' || name === 'goal_done' || name === 'goal_failed') {
          // 立即触发（需求 §五.4）：这些都不该等下一个采样周期。
          this.pendingReason = name
        }
        return
      }
      if (name === 'spawn' || name === 'event_forward' || name === 'kicked') return
      if (!ACTION_LABELS[name]) return
      this.actions.push({ at: now, name, ok, detail: detail || {} })
      if (this.actions.length > 12) this.actions.shift()
      if (name === 'say' && ok) this.says.push(now)
    },

    /** 当前目标失败次数由 agent.js 的执行器同步进来。 */
    noteGoalFailures(count) {
      this.failures = toNumber(count)
    },

    /** 给 GET /state 用：问她「刚才在游戏里干嘛」时要答得上来。 */
    recentActions(limit = 5) {
      return this.actions.slice(-limit).map((entry) => ({
        at: new Date(entry.at).toISOString(),
        action: entry.name,
        ok: entry.ok,
        summary: describeAction(entry),
      }))
    },

    hourly() {
      const now = Date.now()
      this.budget = this.budget.filter((at) => now - at < 3600_000)
      return this.budget
    },

    quota() {
      const window = this.tickStarts.slice(-SILENCE_WINDOW)
      if (!window.length) return { allowed: true, used: 0 }
      // 只留窗口内的开口记录：says 长期不剪会一直长。
      this.says = this.says.filter((at) => at >= window[0])
      const used = this.says.length
      return { allowed: used < SILENCE_QUOTA, used }
    },

    danger(snap) {
      if (!snap) return false
      if (snap.hp <= 8) return true
      if (snap.nearest && snap.nearest.distance <= 6) return true
      if (this.failures >= 3) return true
      return this.events.some((event) => event.label === '死亡' && Date.now() - event.at < 3 * 60_000)
    },

    eventsLine(now, limit) {
      // 相对时间：卡头已经有游戏内时刻，事件再挂一个真实钟点会像两套时钟。
      const rows = this.events
        .slice(-limit)
        .map((event) => event.label + '（' + minutesAgo(event.at, now) + '）')
      return rows.length ? rows.join('；') : '无'
    },

    actionsLine(limit) {
      if (!this.actions.length) return '无'
      return this.actions.slice(-limit).map(describeAction).join('；')
    },

    /**
     * 平静时 5 行，危险/失败时全量（需求 §六）。
     */
    renderCard(reason, now) {
      const state = this.latest || snapshot(deps.state() || {}, now)
      const quota = this.quota()
      const danger = this.danger(state)
      const goal = this.latestGoal || null
      const pos = state.position
        ? '(' + Math.round(toNumber(state.position.x)) + ',' +
          Math.round(toNumber(state.position.y)) + ',' +
          Math.round(toNumber(state.position.z)) + ')'
        : '(未知)'
      const lines = []
      lines.push(
        '【情境卡】第' + state.day + '天 ' + state.clock + '（' + state.period + '）｜血 ' +
          Math.round(state.hp) + '/20 饿 ' + Math.round(state.food) + '/20｜' + pos
      )
      const hostile = state.nearest
        ? toNumber(state.nearest.distance) + ' 格'
        : '无'
      const facilities = ((deps.state() || {}).nearby || []).join('/')
      lines.push(
        '背包：' + inventorySummary((deps.state() || {}).inventory) +
          '｜在线：' + onlineSummary(deps.state() || {}) +
          '（视野内：' + playersSummary((deps.state() || {}).players) + '）' +
          '；敌对 ' + state.hostiles + '，最近 ' + (state.nearest ? state.nearest.name + ' ' + hostile : '无') +
          (facilities ? '｜设施：' + facilities : '')
      )
      lines.push('目标：' + goalSummary(goal, this.failures))
      // 自救卡住时把"缺什么"直接摊给脑子：她不缺决心，缺的是镐子。
      const inventory = (deps.state() || {}).inventory || []
      const plainName = (value) => String(value || '').replace(/^minecraft:/, '')
      const hasPickaxe = inventory.some((item) => /_pickaxe$/.test(plainName(item && item.name)))
      const logs = inventory
        .filter((item) => /_log$/.test(plainName(item && item.name)))
        .reduce((sum, item) => sum + (Number(item && item.count) || 0), 0)
      const escaping = Boolean(goal && goal.kind === 'escape')
      if (!hasPickaxe && (escaping || this.failures >= 2)) {
        lines.push(
          '⚠ 自救：手里没有镐子，石头挖不动' +
            (logs > 0
              ? '；背包有 ' + logs + ' 根原木，先 mc_bot_craft 木板→木棍→木镐，再继续挖'
              : '；背包也没有原木，先弄木头或请主人送工具')
        )
      }
      if (state.plan) lines.push('计划：' + String(state.plan))
      const because = REASON_LABELS[reason] || reason
      lines.push('最近：' + this.eventsLine(now, danger ? 5 : 3) + '（触发：' + because + '）')
      lines.push(
        '最近动作：' + this.actionsLine(danger ? 5 : 3) +
          '｜可用动作：say/idle/goto/follow/gather/stop/set_goal' +
          '/craft/smelt/place/dig/tunnel/container/give/sleep/fish/mount/plant/pillar/bridge/attack' +
          '｜多步的活（造房子、挖矿道、开农田）先用 mc_bot_plan 拆步骤，别一步一个 goal 硬推'
      )
      const hint = planHint(deps.state() || {})
      if (hint) {
        // 提示还不够：实测 20 分钟 0 次调用。命中多步时把 mc_bot_plan 排到动作第一位。
        lines.push('⚠ ' + hint)
        lines.push('本轮优先动作：mc_bot_plan（先用它立计划，立完再逐条执行）')
      }
      // 危险时不受沉默配额约束（需求 §九.2 的例外：被叫、危险、承诺完成）。
      if (!quota.allowed && !danger) {
        lines.push(
          '说话配额：这轮先别开口（最近 ' + SILENCE_WINDOW + ' 次 tick 已经说了 ' + quota.used +
            ' 次；被叫、危险、承诺完成除外）'
        )
      }
      if (danger) {
        const food = Math.round(state.food)
        const hurt = state.hp <= 8 || food <= 6 ||
          Boolean(state.nearest && state.nearest.distance <= 6)
        if (hurt) {
          lines.push(
            '处境：血 ' + Math.round(state.hp) + '/20，饿 ' + food + '/20，' +
              (food <= 6 ? '再不吃会掉血；' : '') +
              (state.nearest ? '最近的敌对是 ' + state.nearest.name + '（' + hostile + '）' : '附近没有敌对')
          )
        }
        if (this.failures >= 3) {
          lines.push('失败：同一件事已经失败 ' + this.failures + ' 次；按规则 4 换做法或先放下')
        }
        lines.push('背包明细：' + inventorySummary((deps.state() || {}).inventory))
      }
      return lines.join('\n')
    },

    idleDue(now) {
      return now - this.lastAttemptAt >= this.idleSecs * 1000
    },

    /** 状态 diff：返回触发原因，没有变化返回空串。 */
    diffReason(snap) {
      const known = this.known
      if (!known) return ''
      if (known.hp - snap.hp >= HP_DROP) return 'blood-loss'
      const near = snap.nearest && snap.nearest.distance <= HOSTILE_NEAR
      const wasNear = known.nearest && known.nearest.distance <= HOSTILE_NEAR
      if (near && (!wasNear || known.nearest.name !== snap.nearest.name)) return 'hostile'
      if (snap.goalDone !== known.goalDone && snap.goalBlock) return 'goal-progress'
      if (known.light !== snap.light) return snap.light === 'day' ? 'dawn' : 'dusk'
      if (known.players.join(',') !== snap.players.join(',')) return 'players'
      return ''
    },

    async fire(reason, snap, urgent) {
      const now = Date.now()
      const budget = this.hourly()
      if (budget.length >= MAX_PER_HOUR) {
        if (!this.budgetWarned) {
          this.budgetWarned = true
          console.log('TICK_BUDGET_EXHAUSTED', budget.length, '/', MAX_PER_HOUR)
        }
        return
      }
      this.lastAttemptAt = now
      this.pendingReason = ''
      this.latest = snap
      this.latestGoal = (deps.state() || {}).goal || null
      const card = this.renderCard(reason, now)
      let result
      try {
        result = await postTick(card)
      } catch (error) {
        console.error('TICK_POST_ERROR', error && error.message ? error.message : error)
        this.scheduleRetry(reason)
        return
      }
      const detail = {
        at: new Date(now).toISOString(),
        reason,
        urgent: Boolean(urgent),
        chars: card.length,
        delivered: Boolean(result && result.delivered),
        skip: (result && result.reason) || '',
      }
      try {
        fs.appendFileSync(TICK_LOG, JSON.stringify(detail) + '\n')
      } catch {}
      if (detail.delivered) {
        this.budget.push(now)
        this.budgetWarned = false
        this.lastTickAt = now
        this.tickStarts.push(now)
        if (this.tickStarts.length > SILENCE_WINDOW) this.tickStarts.shift()
        this.known = snap
        this.retries = 0
        this.retryAt = 0
        // 只有「什么都没发生、单纯闲得发慌」才累加；任何事件/状态变化都清零。
        this.quietStreak = reason === 'idle' ? this.quietStreak + 1 : 0
        if (this.quietStreak >= QUIET_TICKS) {
          // 连续几次都没新东西：空闲窗口允许落在 180–300 秒（发呆也是生活）。
          this.idleSecs = QUIET_IDLE_MIN + Math.random() * (QUIET_IDLE_MAX - QUIET_IDLE_MIN)
        }
        console.log('TICK_DELIVERED', reason, card.length)
        return
      }
      if (detail.skip === 'busy') {
        this.scheduleRetry(reason)
        return
      }
      // owner-active / unread-pending：主人在聊，这一轮不打扰，等下一个窗口。
      this.known = snap
      this.quietStreak = 0
      console.log('TICK_SKIPPED', detail.skip)
    },

    scheduleRetry(reason) {
      if (this.retries >= MAX_RETRIES) {
        this.retries = 0
        return
      }
      this.retries += 1
      this.retryAt = Date.now() + RETRY_MS
      this.retryReason = reason
    },

    async sample() {
      if (!enabled) return
      if (this.inFlight) return
      if (deps.isBusy() || !deps.isConnected()) return
      const raw = deps.state()
      if (!raw || !raw.ok) return
      // 长期目标还活着的时候不要插一脚：执行器就是她自己的手，正在按她的
      // 意思一块块做；这时候再来一张 tick 卡，她会去钓鱼/睡觉/走开，把
      // 执行器打断（实测：建到 9/23 时她去钓鱼，目标随即被标成做不动）。
      // 目标卡住（stalled）时例外——那正是要她想个新办法的时刻。
      if (raw.goal && !raw.goal.stalled) return
      this.inFlight = true
      try {
        const now = Date.now()
        const snap = snapshot(raw, now)
        this.latest = snap
        this.latestGoal = raw.goal || null
        // 第一帧只立基线，不触发：否则「刚上线就被打了一下」这种变化没有参照物，
        // 要等到第一次 tick 才看得见。
        if (!this.known) {
          this.known = snap
        }
        if (this.retryAt) {
          if (now < this.retryAt) return
          const reason = this.retryReason || 'retry'
          this.retryAt = 0
          this.retryReason = ''
          await this.fire(reason, snap, true)
          return
        }
        const reason = this.pendingReason || this.diffReason(snap)
        if (reason) {
          const urgent = reason === 'death' || reason === 'goal_done' || reason === 'goal_failed'
          if (urgent || now - this.lastAttemptAt >= MIN_GAP_SECS * 1000) {
            await this.fire(reason, snap, urgent)
          }
          return
        }
        if (this.idleDue(now)) {
          await this.fire('idle', snap, false)
        }
      } finally {
        this.inFlight = false
      }
    },

    start() {
      if (!enabled) {
        console.log(
          'TICK_DISABLED',
          'BRAIN_ENABLED=' + (process.env.BRAIN_ENABLED || '0'),
          'URL=' + (TICK_URL ? 'set' : 'empty')
        )
        return
      }
      if (this.timer) return
      this.timer = setInterval(() => {
        this.sample().catch((error) =>
          console.error('TICK_ERROR', error && error.message ? error.message : error)
        )
      }, SAMPLE_MS)
      console.log('TICK_ENABLED', TICK_URL, 'max/h', MAX_PER_HOUR, 'idle', IDLE_SECS + 's')
    },
  }
  return brain
}
