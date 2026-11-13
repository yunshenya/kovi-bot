import http from 'node:http'
import fs from 'node:fs'
import path from 'node:path'
import crypto from 'node:crypto'
import dns from 'node:dns'

// 这台机器到 Mojang 的 IPv6 不通：优先 A 记录，避免每次连接先等 IPv6 超时。
dns.setDefaultResultOrder('ipv4first')
import mineflayer from 'mineflayer'
import pathfinderPkg from 'mineflayer-pathfinder'
const { pathfinder, Movements, goals } = pathfinderPkg
import collectBlockPkg from 'mineflayer-collectblock'
import { createBrain } from './tick.js'
const collectBlock = collectBlockPkg.plugin || collectBlockPkg.default || collectBlockPkg

const HOST = process.env.MC_HOST || 'minecraft.yunshen.life'
const PORT = Number(process.env.MC_PORT || 25565)
const VERSION = process.env.MC_VERSION || '1.21.11'
const USERNAME = process.env.MC_USERNAME || 'yunxi'
const AUTH_DIR = process.env.MC_AUTH_DIR || path.join(process.env.HOME, '.mc-agent', 'auth')
const API_PORT = Number(process.env.AGENT_PORT || 6097)
const TOKEN_FILE = process.env.AGENT_TOKEN_FILE || path.join(process.env.HOME, '.mc-agent', 'api-token')
const LOG_DIR = process.env.HOME + '/.mc-agent'
const ACTION_LOG = path.join(LOG_DIR, 'actions.jsonl')
// 重连退避：15s → 30s → 60s → 120s → 240s → 300s 封顶。
const RECONNECT_BASE_MS = 15000
const RECONNECT_MAX_MS = 300000
let reconnectAttempts = 0

fs.mkdirSync(AUTH_DIR, { recursive: true, mode: 0o700 })
fs.mkdirSync(LOG_DIR, { recursive: true, mode: 0o700 })

if (!fs.existsSync(TOKEN_FILE)) {
  fs.writeFileSync(TOKEN_FILE, crypto.randomBytes(32).toString('hex'), { mode: 0o600 })
}
const API_TOKEN = fs.readFileSync(TOKEN_FILE, 'utf8').trim()

let bot = null
let status = { connected: false, username: null, lastError: null, lastAction: null, startedAt: Date.now() }

// ── 像人一点的状态与社交 ────────────────────────────────────────────────
let activity = '发呆'

function setActivity(text) {
  activity = text
}

// 说话与打招呼都不再由规则决定：说与不说只由那颗脑子调 mc_bot_chat
// （见 deploy/mc-agent/README.md「单脑」一节）。规则自己开口就是第二个声音。
const recentChat = []
let lastEvent = null

let brain = null

function note(action, ok, detail) {
  const row = { at: new Date().toISOString(), action, ok, detail: detail ?? null }
  status.lastAction = row
  try { fs.appendFileSync(ACTION_LOG, JSON.stringify(row) + '\n') } catch {}
  // 动作与事件都要进卡：失败原因不写进 journal，下一张卡就只能看见"没动"。
  if (brain) brain.observe(action, ok, detail)
}

// 人味延迟（需求 §九.4）：固定节奏的即时响应最像机器。
function jitter(minMs, maxMs) {
  return new Promise((resolve) => setTimeout(resolve, minMs + Math.random() * (maxMs - minMs)))
}

function withTimeout(promise, ms, label) {
  let timer
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(label + ' timeout after ' + ms + 'ms')), ms)
  })
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer))
}

function connect() {
  bot = mineflayer.createBot({
    host: HOST, port: PORT, version: VERSION,
    username: USERNAME, auth: 'microsoft', profilesFolder: AUTH_DIR,
    onMsaCode: (d) => console.log('DEVICE_CODE_URL', d.verification_uri, 'DEVICE_CODE', d.user_code),
  })
  bot.loadPlugin(pathfinder)
  bot.loadPlugin(collectBlock)

  bot.once('login', () => {
    status.connected = true
    status.username = bot.username
    status.lastError = null
    const moves = new Movements(bot)
    moves.canDig = false
    moves.allow1by1towers = false
    bot.pathfinder.setMovements(moves)
    console.log('LOGIN', bot.username)
  })

  bot.once('spawn', () => {
    reconnectAttempts = 0
    note('spawn', true, bot.entity.position)
    console.log('SPAWN', JSON.stringify(bot.entity.position))
  })

  bot.on('chat', (username, message) => {
    if (username === bot.username) return
    recentChat.push({ from: username, message, at: Date.now() })
    if (recentChat.length > 30) recentChat.shift()
    maybeReact(username, message)
  })

  bot.on('death', () => { lastEvent = { type: 'death', at: Date.now() }; note('death', false, null) })
  bot.on('kicked', (reason) => {
    status.connected = false
    status.lastError = 'kicked: ' + JSON.stringify(reason)
    console.error('KICKED', JSON.stringify(reason))
  })
  bot.on('error', (e) => {
    status.lastError = e && e.message ? e.message : String(e)
    console.error('BOT_ERROR', status.lastError)
    // 认证/网络错误不一定会触发 `end`，不主动断开就会永远停在这里。
    setTimeout(() => {
      if (!status.connected) {
        try { bot.quit() } catch {}
      }
    }, 3000)
  })
  bot.on('end', (reason) => {
    status.connected = false
    // 被踢/掉线后不要每 15 秒硬撞一次：GriefPrevention 的 anti-spam 会给
    // "太频繁的登录" 记分（LoginCooldownSeconds），服务器那边还有
    // connection-throttle。指数退避到 5 分钟封顶，成功进服就清零。
    const delay = Math.min(RECONNECT_BASE_MS * 2 ** reconnectAttempts, RECONNECT_MAX_MS)
    reconnectAttempts += 1
    console.error('END', JSON.stringify(reason), 'reconnect in', delay + 'ms')
    setTimeout(connect, delay)
  })
}

function pos() {
  if (!bot || !bot.entity) return null
  const p = bot.entity.position
  return { x: Math.round(p.x * 10) / 10, y: Math.round(p.y * 10) / 10, z: Math.round(p.z * 10) / 10 }
}

function summary() {
  if (!bot || !bot.entity) {
    return { ok: false, error: 'bot not spawned', status }
  }
  const inv = bot.inventory.items().map((i) => ({ name: i.name, count: i.count }))
  const players = Object.values(bot.players)
    .filter((p) => p.entity && p.username !== bot.username)
    .map((p) => ({ name: p.username, distance: Math.round(p.entity.position.distanceTo(bot.entity.position)) }))
    .sort((a, b) => a.distance - b.distance)
  let hostile = 0, passive = 0, items = 0
  for (const e of Object.values(bot.entities)) {
    if (e === bot.entity) continue
    if (e.kind === 'Hostile mobs') hostile++
    else if (e.kind === 'Passive mobs') passive++
    else if (e.name === 'item') items++
  }
  let nearestHostile = null
  for (const e of Object.values(bot.entities)) {
    if (!isHostile(e)) continue
    const d = e.position.distanceTo(bot.entity.position)
    if (!nearestHostile || d < nearestHostile.distance) {
      nearestHostile = { name: e.name, distance: Math.round(d * 10) / 10 }
    }
  }
  const below = bot.blockAt(bot.entity.position.offset(0, -1, 0))
  const at = bot.blockAt(bot.entity.position)
  return {
    ok: true,
    username: bot.username,
    activity,
    goal,
    goalStalled: Boolean(goal && goal.stalled),
    position: pos(),
    dimension: bot.game.dimension,
    health: bot.health,
    food: bot.food,
    timeOfDay: bot.time.timeOfDay,
    isDay: bot.time.timeOfDay < 13000,
    weather: bot.thunderState > 0 ? 'thunder' : (bot.rainState > 0 ? 'rain' : 'clear'),
    heldItem: bot.heldItem ? { name: bot.heldItem.name, count: bot.heldItem.count } : null,
    inventory: inv,
    players,
    entities: { hostile, passive, items },
    nearestHostile,
    blockBelow: below ? below.name : null,
    blockAt: at ? at.name : null,
    day: dayOf(),
    clock: clockOf(bot.time.timeOfDay),
    goalFailures,
    recentActions: brain ? brain.recentActions(5) : [],
    brain: brain && brain.enabled
      ? { enabled: true, lastTickAt: brain.lastTickAt, budgetUsed: brain.hourly().length, maxPerHour: brain.maxPerHour }
      : { enabled: false },
    recentChat: recentChat.slice(-10),
    lastEvent,
    status,
  }
}

/** 只有 /state 与 tick 卡用：世界第几天。 */
function dayOf() {
  if (!bot || !bot.time) return 1
  return Math.floor(Number(bot.time.age || 0) / 24000) + 1
}

function clockOf(timeOfDay) {
  const tod = ((Number(timeOfDay) % 24000) + 24000) % 24000
  const hours = (tod / 1000 + 6) % 24
  return String(Math.floor(hours)).padStart(2, '0') + ':' +
    String(Math.floor((hours % 1) * 60)).padStart(2, '0')
}

async function doAction(body) {
  busy++
  try {
    return await doActionInner(body)
  } finally {
    busy--
  }
}

async function doActionInner(body) {
  if (!bot || !bot.entity) throw new Error('bot not spawned')
  const action = String(body.action || '')
  const a = body.args || {}
  // 说话前 1–3 秒、动作前 0.3–1.2 秒（需求 §九.4）。`stop` 不延迟：停手是安全动作。
  if (action === 'say') await jitter(1000, 3000)
  else if (action !== 'stop') await jitter(300, 1200)
  switch (action) {
    case 'say': {
      const text = String(a.text || '').slice(0, 200)
      if (!text.trim()) throw new Error('text required')
      bot.chat(text)
      setActivity('说话')
      return { said: text }
    }
    case 'goto': {
      const x = Math.floor(Number(a.x)), y = Math.floor(Number(a.y)), z = Math.floor(Number(a.z))
      if (![x, y, z].every(Number.isFinite)) throw new Error('x,y,z required')
      await withTimeout(new Promise((resolve, reject) => {
        const onGoal = () => { bot.removeListener('goal_reached', onGoal); resolve() }
        bot.once('goal_reached', onGoal)
        bot.pathfinder.setGoal(new goals.GoalBlock(x, y, z))
        setTimeout(() => reject(new Error('no path')), 60000)
      }), 65000, 'goto')
      setActivity('走到 (' + x + ',' + y + ',' + z + ')')
      return { position: pos() }
    }
    case 'follow': {
      const target = String(a.player || '')
      const p = bot.players[target]
      if (!p || !p.entity) throw new Error('player not found: ' + target)
      const dist = Math.max(1, Math.min(8, Number(a.distance || 3)))
      bot.pathfinder.setGoal(new goals.GoalFollow(p.entity, dist), true)
      setActivity('跟着 ' + target)
      return { following: target, distance: dist }
    }
    case 'stop': {
      bot.pathfinder.setGoal(null)
      bot.clearControlStates()
      setActivity('发呆')
      return { stopped: true }
    }
    case 'look': {
      if (a.x !== undefined) {
        await withTimeout(bot.lookAt(new Vec3(Number(a.x), Number(a.y), Number(a.z))), 5000, 'look')
      } else {
        await withTimeout(bot.look(Number(a.yaw || 0), Number(a.pitch || 0)), 5000, 'look')
      }
      return { ok: true }
    }
    case 'jump': {
      bot.setControlState('jump', true)
      await new Promise((r) => setTimeout(r, 300))
      bot.setControlState('jump', false)
      return { jumped: true }
    }
    case 'mine': {
      const name = String(a.block || '')
      const count = Math.max(1, Math.min(64, Number(a.count || 1)))
      setActivity('挖 ' + name)
      const id = bot.registry.blocksByName[name]
      if (!id) throw new Error('unknown block: ' + name)
      const found = bot.findBlocks({ matching: id.id, maxDistance: Number(a.radius || 32), count })
      if (!found.length) throw new Error('no ' + name + ' nearby')
      const dug = []
      for (const p of found) {
        const b = bot.blockAt(p)
        if (!b) continue
        await withTimeout(bot.collectBlock.collect(b, { ignoreNoPath: true }), 30000, 'mine')
        dug.push({ x: p.x, y: p.y, z: p.z, name: b.name })
        if (dug.length >= count) break
      }
      return { mined: dug }
    }
    case 'place': {
      const name = String(a.block || '')
      const item = bot.inventory.items().find((i) => i.name === name)
      if (!item) throw new Error('not holding ' + name)
      const ref = bot.blockAt(new Vec3(Number(a.x), Number(a.y), Number(a.z)))
      if (!ref) throw new Error('no reference block')
      await withTimeout(bot.equip(item, 'hand'), 5000, 'equip')
      await withTimeout(bot.placeBlock(ref, new Vec3(0, 1, 0)), 10000, 'place')
      return { placed: name }
    }
    case 'attack': {
      const target = String(a.entity || '')
      const e = Object.values(bot.entities).find((x) => x !== bot.entity && x.name === target)
      if (!e) throw new Error('entity not found: ' + target)
      if (e.type === 'player') throw new Error('refusing to attack players')
      await withTimeout(bot.attack(e), 5000, 'attack')
      return { attacked: target }
    }
    case 'equip': {
      const item = bot.inventory.items().find((i) => i.name === String(a.item || ''))
      if (!item) throw new Error('not in inventory')
      await withTimeout(bot.equip(item, 'hand'), 5000, 'equip')
      return { equipped: item.name }
    }
    case 'drop': {
      const item = bot.inventory.items().find((i) => i.name === String(a.item || ''))
      if (!item) throw new Error('not in inventory')
      const n = Math.max(1, Math.min(item.count, Number(a.count || 1)))
      await withTimeout(bot.toss(item.type, null, n), 5000, 'drop')
      return { dropped: item.name, count: n }
    }
    case 'wait': {
      const ms = Math.max(100, Math.min(60000, Number(a.ms || 1000)))
      await new Promise((r) => setTimeout(r, ms))
      return { waited: ms }
    }
    case 'goal': {
      if (a.clear) {
        setGoal(null)
        return { cleared: true }
      }
      const block = String(a.block || '')
      if (!block) throw new Error('block required')
      const count = Math.max(1, Math.min(256, Number(a.count || 16)))
      const note = String(a.note || '').slice(0, 120)
      setGoal({ kind: 'gather', block, count, done: 0, note })
      return { goal }
    }
    default:
      throw new Error('unknown action: ' + action)
  }
}

function json(res, code, body) {
  const data = JSON.stringify(body)
  res.writeHead(code, { 'content-type': 'application/json; charset=utf-8', 'content-length': Buffer.byteLength(data) })
  res.end(data)
}

function readBody(req) {
  return new Promise((resolve, reject) => {
    let raw = ''
    req.on('data', (c) => { raw += c; if (raw.length > 65536) req.destroy() })
    req.on('end', () => { try { resolve(raw ? JSON.parse(raw) : {}) } catch (e) { reject(e) } })
    req.on('error', reject)
  })
}

const server = http.createServer(async (req, res) => {
  const auth = req.headers.authorization || ''
  if (auth !== 'Bearer ' + API_TOKEN) return json(res, 401, { ok: false, error: 'unauthorized' })

  if (req.method === 'GET' && req.url === '/health') return json(res, 200, { ok: true, status })
  if (req.method === 'GET' && req.url === '/state') return json(res, 200, summary())
  if (req.method === 'POST' && req.url === '/action') {
    let body = {}
    try {
      body = await readBody(req)
      const result = await doAction(body)
      note(body.action, true, result)
      return json(res, 200, { ok: true, result, state: summary() })
    } catch (e) {
      const msg = e && e.message ? e.message : String(e)
      // 失败要落到具体动作名下：卡里的「最近动作」靠它显示「同一件事失败了几次」。
      note(String(body.action || 'action'), false, { error: msg })
      return json(res, 400, { ok: false, error: msg })
    }
  }
  if (req.method === 'GET' && req.url === '/goal') {
    return json(res, 200, { ok: true, goal, goalFailures })
  }
  if (req.method === 'POST' && req.url === '/goal') {
    try {
      const body = await readBody(req)
      if (body.clear) {
        setGoal(null)
        return json(res, 200, { ok: true, goal: null })
      }
      if (!body.kind) return json(res, 400, { ok: false, error: 'kind required' })
      // 走 setGoal：新目标要清掉上一轮的失败次数与 stalled，否则新目标一上来
      // 就带着「做不动了」的状态。
      setGoal({ kind: body.kind, block: body.block, count: body.count, done: 0 })
      return json(res, 200, { ok: true, goal })
    } catch (e) {
      return json(res, 400, { ok: false, error: String(e) })
    }
  }
  if (req.method === 'POST' && req.url === '/react') {
    try {
      const body = await readBody(req)
      if (!body.from || !body.text) return json(res, 400, { ok: false, error: 'from/text required' })
      if (!MC_EVENT_URL || !MC_EVENT_TOKEN) {
        return json(res, 400, { ok: false, error: 'MC_EVENT_URL/MC_EVENT_TOKEN 没配：游戏聊天没有去处' })
      }
      postGameEvent(String(body.from), String(body.text)).catch(() => {})
      return json(res, 200, { ok: true, forwarded: true })
    } catch (e) {
      return json(res, 400, { ok: false, error: String(e) })
    }
  }
  return json(res, 404, { ok: false, error: 'not found' })
})

server.listen(API_PORT, '127.0.0.1', () => console.log('AGENT_LISTEN', API_PORT))

// Vec3 is exported by mineflayer's vec3 dependency; import lazily to keep the rest of the file readable.
import { Vec3 } from 'vec3'


// ── 生存反射 ────────────────────────────────────────────────────────────
// 没有装备时也不能站在出生点等死：3 格内自动反击，低血往后跑，饿了吃东西。
// 只在没有显式动作（busy == 0）时生效，避免和 goto/mine 抢寻路。
let busy = 0
let eating = false
let lastEatAt = 0
let lastAttackAt = 0
let lastReflexLog = 0

const HOSTILE_NAMES = new Set([
  'zombie','husk','drowned','skeleton','stray','creeper','spider','cave_spider','witch',
  'slime','magma_cube','enderman','zombie_villager','pillager','vindicator','evoker','ravager',
  'phantom','blaze','ghast','piglin','piglin_brute','hoglin','zoglin','wither_skeleton',
  'guardian','elder_guardian','shulker','silverfish','endermite','vex','warden','breeze','bogged',
])

const FOOD_NAMES = new Set([
  'bread','cooked_beef','cooked_porkchop','cooked_chicken','cooked_mutton','cooked_salmon',
  'cooked_cod','baked_potato','apple','golden_apple','carrot','melon_slice','sweet_berries',
  'cooked_rabbit',
])

function isHostile(e) {
  if (!e || e === bot.entity || e.type === 'player') return false
  return e.kind === 'Hostile mobs' || HOSTILE_NAMES.has(e.name)
}

function bestWeapon() {
  const rank = (name) => {
    if (name.endsWith('_sword')) return 5
    if (name.endsWith('_axe')) return 4
    if (name.endsWith('_pickaxe')) return 2
    return 0
  }
  let best = null
  for (const item of bot.inventory.items()) {
    const r = rank(item.name)
    if (r === 0) continue
    if (!best || r > rank(best.name)) best = item
  }
  return best
}

async function reflex() {
  if (!bot || !bot.entity || !status.connected || eating) return
  const emergency = bot.health <= 8
  if (busy > 0 && !emergency) return
  const me = bot.entity
  const now = Date.now()

  if (!eating && bot.food <= 16 && now - lastEatAt > 5000) {
    const food = bot.inventory.items().find((i) => FOOD_NAMES.has(i.name))
    if (food) {
      eating = true
      lastEatAt = now
      try {
        if (!bot.heldItem || bot.heldItem.name !== food.name) await bot.equip(food, 'hand')
        await bot.consume()
      } catch (e) {
        // 被打断或没有饥饿值都会抛；下一步再说。
      } finally {
        eating = false
      }
      return
    }
  }

  const nearest = bot.nearestEntity(
    (e) => isHostile(e) && e.position.distanceTo(me.position) <= 8,
  )
  if (!nearest) return
  const dist = nearest.position.distanceTo(me.position)

  // 低血先脱离：朝反方向跑一小段。
  if (bot.health <= 6 && dist <= 5) {
    const dir = me.position.clone().minus(nearest.position)
    if (dir.length() > 0) dir.normalize()
    const away = me.position.clone().plus(dir.scaled(4))
    try { await bot.lookAt(away) } catch {}
    bot.setControlState('forward', true)
    bot.setControlState('sprint', true)
    bot.setControlState('jump', dist < 3)
    setTimeout(() => { try { bot.clearControlStates() } catch {} }, 1200)
    if (now - lastReflexLog > 8000) {
      lastReflexLog = now
      note('reflex_flee', true, { health: bot.health, target: nearest.name })
    }
    return
  }

  if (dist <= 3.0 && now - lastAttackAt > 550) {
    lastAttackAt = now
    const weapon = bestWeapon()
    try {
      if (weapon && (!bot.heldItem || bot.heldItem.name !== weapon.name)) {
        await bot.equip(weapon, 'hand')
      }
    } catch {}
    try { bot.attack(nearest) } catch {}
    if (now - lastReflexLog > 10000) {
      lastReflexLog = now
      note('reflex_fight', true, { target: nearest.name, health: bot.health })
    }
  }
}


// ── 游戏聊天：只转发，不在这里回话 ────────────────────────────────────
// 有人叫她、或主人说话时，把这句话交给 kovi-bot 的 /api/mc/event——回复由
// 那颗脑子用 mc_bot_chat 发回游戏。sidecar 自己不再调模型，也不再写人格提示。
const OWNER_NAME = (process.env.MC_OWNER_NAME || '').trim()
const MC_EVENT_URL = (process.env.MC_EVENT_URL || '').trim()
const MC_EVENT_TOKEN = process.env.MC_EVENT_TOKEN || ''
const HER_NAMES = ['芸汐', 'yunxi4869', 'yunxi']
const lastReactAt = new Map()

function mentionsHer(text) {
  const t = String(text || '')
  return HER_NAMES.some((n) => t.includes(n))
}

async function postGameEvent(from, message) {
  try {
    const res = await withTimeout(
      fetch(MC_EVENT_URL, {
        method: 'POST',
        headers: {
          'content-type': 'application/json',
          authorization: 'Bearer ' + MC_EVENT_TOKEN,
          'x-mc-token': MC_EVENT_TOKEN,
        },
        body: JSON.stringify({ from, text: message }),
      }),
      8000,
      'mc-event',
    )
    if (!res.ok) {
      console.error('MC_EVENT_HTTP', res.status)
      return
    }
    note('event_forward', true, { from })
  } catch (e) {
    console.error('MC_EVENT_ERROR', e && e.message ? e.message : e)
  }
}

function maybeReact(from, message) {
  if (!from || from === bot.username) return
  const now = Date.now()
  // 同一个人 15 秒内只转一次：她要不要理、理几句由那颗脑子决定。
  if (now - (lastReactAt.get(from) || 0) < 15000) return
  if (!mentionsHer(message) && from !== OWNER_NAME) return
  lastReactAt.set(from, now)
  if (!MC_EVENT_URL || !MC_EVENT_TOKEN) return
  postGameEvent(from, message).catch(() => {})
}

function startReflexes() {
  setInterval(() => {
    reflex().catch((e) => console.error('REFLEX_ERROR', e && e.message ? e.message : e))
  }, 600)
}


// ── 目标执行器：只执行那颗脑子下达的目标 ────────────────────────────────
// 分工（需求 §一）：脑子决定「做什么」（mc_bot_goal / tick），这里只负责
// 「怎么做」：推进一步、记失败、完成时报一声。规则不再自己挑目标，也不自己
// 决定休息/探索——那是第二个决策者，正是这一轮要拆掉的东西。
const GOAL_FILE = path.join(LOG_DIR, 'goal.json')
const GOAL_STEP_MS = 2500
let goal = null
let lastGoalStepAt = 0
let goalFailures = 0

function loadGoal() {
  try { return JSON.parse(fs.readFileSync(GOAL_FILE, 'utf8')) } catch { return null }
}
function saveGoal(g) {
  try { fs.writeFileSync(GOAL_FILE, JSON.stringify(g)) } catch {}
}
function setGoal(next) {
  goal = next
  goalFailures = 0
  if (goal) {
    goal.owner = true
    goal.stalled = false
  }
  saveGoal(goal)
  if (next) setActivity(next.note ? '去做：' + next.note : '去做：采集 ' + next.block)
  else setActivity('发呆')
  if (brain) brain.noteGoalFailures(0)
}

async function stepGather(g) {
  setActivity('砍 ' + g.block)
  const id = bot.registry.blocksByName[g.block]
  if (!id) throw new Error('unknown block: ' + g.block)
  const found = bot.findBlocks({ matching: id.id, maxDistance: 24, count: 4 })
  if (!found.length) throw new Error('附近没有 ' + g.block)
  let lastError = null
  for (const pos of found) {
    const block = bot.blockAt(pos)
    if (!block) continue
    busy++
    try {
      await withTimeout(bot.collectBlock.collect(block, { ignoreNoPath: true }), 20000, 'goal-gather')
      g.done = (g.done || 0) + 1
      if (g.done >= (g.count || 16)) {
        const done = g.done
        goal = null
        goalFailures = 0
        saveGoal(null)
        setActivity('歇一会儿')
        note('goal_done', true, { block: g.block, done })
      } else {
        saveGoal(goal)
      }
      return
    } catch (e) {
      // 树冠上的方块可能够不着：换下一个候选，不要整步失败。
      lastError = e
    } finally {
      busy--
    }
  }
  throw lastError || new Error('够不着 ' + g.block)
}

async function goalTick() {
  if (!goal || goal.stalled) return
  if (!bot || !bot.entity || !status.connected || busy > 0 || eating) return
  const now = Date.now()
  if (now - lastGoalStepAt < GOAL_STEP_MS) return
  lastGoalStepAt = now
  try {
    if (goal.kind !== 'gather') throw new Error('不认识的目标类型: ' + goal.kind)
    await stepGather(goal)
  } catch (e) {
    goalFailures++
    const message = e && e.message ? e.message : String(e)
    // 失败必须进卡（需求 §九.5）：下一张卡里要看得见「同一件事失败了几次」。
    note('goal_gather', false, { block: goal ? goal.block : '', error: message, failures: goalFailures })
    if (goalFailures >= 3 && goal) {
      // 连续三次做不动就停下，不自己绕路、不自己换目标：把失败写进卡里，
      // 让那颗脑子决定换做法还是先放下（需求 §五.4 / §九.5）。
      goal.stalled = true
      goal.failures = goalFailures
      saveGoal(goal)
      setActivity('目标做不动了')
      note('goal_failed', false, { block: goal.block, failures: goalFailures })
    }
  }
  if (brain) brain.noteGoalFailures(goalFailures)
}

function startGoalRunner() {
  goal = loadGoal()
  if (goal && goal.kind !== 'gather') {
    // 旧版本的规则自主会在 goal.json 里留下 instinct 目标（比如 explore）。
    // 现在只有那颗脑子能下目标，这种残留直接丢掉：留着会让执行器每 2.5 秒
    // 失败一次，还会在重连后立刻触发一次没用的 tick。
    console.warn('GOAL_DROPPED', '不支持的目标类型', goal.kind)
    goal = null
    saveGoal(null)
  }
  if (goal) {
    goalFailures = Number.isFinite(goal.failures) ? goal.failures : 0
    if (goalFailures === 0) goalFailures = 0
    if (goal.stalled) setActivity('目标做不动了')
    if (brain) brain.noteGoalFailures(goalFailures)
  }
  setInterval(() => {
    goalTick().catch((e) => console.error('GOAL_ERROR', e && e.message ? e.message : e))
  }, 1000)
}

startReflexes()
// 决策引擎：只按节奏问那颗脑子「现在做什么」，以及在真的发生了什么时立刻问。
// 没有 TICK_URL/TICK_TOKEN 或 BRAIN_ENABLED!=1 时它只打印 TICK_DISABLED，
// 游戏里就只剩反射与已下达目标的执行。
brain = createBrain({
  state: summary,
  isBusy: () => busy > 0 || eating,
  isConnected: () => Boolean(status.connected && bot && bot.entity),
})
brain.start()
startGoalRunner()
connect()
