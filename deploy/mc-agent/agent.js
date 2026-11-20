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
import { createBrain } from './tick.js'
import { createSnapshot, renderFirstPerson } from './render.js'
import { closeViewer, viewerScreenshot, viewerStatus } from './viewer.js'
import { createTextureStore } from './textures.js'
import { summarisePlayers } from './players.js'
import {
  activeBlacklist,
  decideCombat,
  fleeTarget,
  noteAttackFailure,
  shouldReflexAttack,
  shouldReflexFlee,
  isRangedHostile,
  isThreatened,
  shouldFleeRanged,
} from './combat.js'
import { pickStandableY, roamTarget, shouldKeepRoaming } from './roam.js'
import { goalFromIdleChoice, chooseIdleGoal } from './autopilot.js'
import { deathStreak, homeFromEnv, shelterGoal, shouldFlee } from './survive.js'
import {
  ENCLOSED,
  boxedIn,
  classifyFailure,
  escalateToDigOut,
  escapeProbeTargets,
  pathGetsOut,
  pickTunnelDirection,
  recoveryFor,
  resumeEscapeHops,
  switchTo,
} from './recover.js'
import { pickFood } from './food.js'
import { OUTPUT_SLOT, dirtyGridSlots, findSourceSlot, missingIngredients } from './craft_gui.js'
import { canSleep, restAction, restUntil, shouldRest } from './rest.js'
import { pickJunk } from './storage.js'
import { DEFAULT_END, DEFAULT_START, inBedtime, msUntilWake, parseHour } from './bedtime.js'
import { createPlan, describePlan, markDone, markFailed, nextStep, planFinished } from './plan.js'
import {
  MARKER_ANIMAL,
  MARKER_HOSTILE,
  MARKER_OTHER,
  MARKER_PLAYER,
  MARKER_SELF,
  colorFor,
  createCanvas,
  shade,
} from './map.js'

const HOST = process.env.MC_HOST || 'minecraft.yunshen.life'
const PORT = Number(process.env.MC_PORT || 25565)
const VERSION = process.env.MC_VERSION || '1.21.11'
const USERNAME = process.env.MC_USERNAME || 'yunxi'
const AUTH_DIR = process.env.MC_AUTH_DIR || path.join(process.env.HOME, '.mc-agent', 'auth')
const API_PORT = Number(process.env.AGENT_PORT || 6097)
const TOKEN_FILE = process.env.AGENT_TOKEN_FILE || path.join(process.env.HOME, '.mc-agent', 'api-token')
const LOG_DIR = process.env.HOME + '/.mc-agent'
const ACTION_LOG = path.join(LOG_DIR, 'actions.jsonl')
const SHOT_DIR = path.join(LOG_DIR, 'shots')
const SHOT_SCALE = 8 // 每格 8 像素
const SHOT_KEEP = 24 // 只留最近 24 张，别把磁盘堆满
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

const AIR_NAMES = new Set(['air', 'cave_air', 'void_air'])
// 方块贴图：minecraft-assets 按版本给 16×16 PNG。装不上/取不到就返回 null，
// 渲染退回纯色——截图不该因为一张贴图挂掉。
let textureStore = null
let textureVersion = null
async function getTextures() {
  const version = (bot && bot.version) || VERSION
  if (textureStore && textureVersion === version) return textureStore
  try {
    const mod = await import('minecraft-assets')
    const load = mod.default || mod
    const assets = load(version)
    const content = assets.textureContent || {}
    textureStore = createTextureStore({
      resolve: (name) => {
        const entry = content[name]
        return entry && typeof entry.texture === 'string' ? entry.texture : null
      },
    })
    textureVersion = version
  } catch (e) {
    console.error('TEXTURES_UNAVAILABLE', e && e.message ? e.message : String(e))
    textureStore = null
  }
  return textureStore
}

const VIEW_WIDTH = 480
const VIEW_HEIGHT = 270
const VIEW_RADIUS = 24
const VIEW_HEIGHT_SPAN = 12

/**
 * 第一人称画面：从她的眼睛做体素光线投射。
 *
 * 读一次方块表（约 60k 格）比在射线里逐格调 blockAt 快两个数量级；表外一律
 * 当空气，所以远景靠雾和天空补。
 */
async function renderView() {
  const p = bot.entity.position
  const snapshot = createSnapshot({
    readBlock: (x, y, z) => {
      const block = bot.blockAt(new Vec3(x, y, z))
      return block ? block.name : 'air'
    },
    center: [Math.floor(p.x), Math.floor(p.y), Math.floor(p.z)],
    radius: VIEW_RADIUS,
    height: VIEW_HEIGHT_SPAN,
  })
  const night = Boolean(bot.time && bot.time.timeOfDay > 13000 && bot.time.timeOfDay < 23000)
  const textures = await getTextures()
  const canvas = renderFirstPerson({
    snapshot,
    textures,
    eye: [p.x, p.y + 1.62, p.z], // 眼高：脚 + 1.62
    yaw: bot.entity.yaw || 0,
    pitch: bot.entity.pitch || 0,
    width: VIEW_WIDTH,
    height: VIEW_HEIGHT,
    fov: 70,
    hud: {
      health: bot.health,
      food: bot.food,
      hotbarSlot: bot.quickBarSlot || 0,
    },
    night,
  })
  return {
    png: canvas.toPng(),
    size: { width: VIEW_WIDTH, height: VIEW_HEIGHT },
    blocks: snapshot.solid,
    night,
    eye: { x: Number(p.x.toFixed(1)), y: Number((p.y + 1.62).toFixed(1)), z: Number(p.z.toFixed(1)) },
    yaw: Number((bot.entity.yaw || 0).toFixed(2)),
    pitch: Number((bot.entity.pitch || 0).toFixed(2)),
  }
}

/**
 * 把她身边的方块画成一张俯视图。
 *
 * 不是"渲染画面"——mineflayer 没有渲染器，她看到的是方块数据。这张图是
 * 她的**真实视野**：脚下每一格的方块（含墙和家具）、周围的生物位置、她
 * 自己朝哪儿。所以它能回答"你在干什么"，而且不含任何伪造的示意图。
 */
function renderShot(radius) {
  const p = bot.entity.position
  const cx = Math.floor(p.x)
  const cy = Math.floor(p.y)
  const cz = Math.floor(p.z)
  const span = radius * 2 + 1
  const size = span * SHOT_SCALE
  const canvas = createCanvas(size, size, [18, 20, 26])
  let blocks = 0
  for (let dz = -radius; dz <= radius; dz++) {
    for (let dx = -radius; dx <= radius; dx++) {
      const ground = bot.blockAt(new Vec3(cx + dx, cy - 1, cz + dz))
      const here = bot.blockAt(new Vec3(cx + dx, cy, cz + dz))
      let color = [34, 36, 44] // 悬空/未加载
      if (ground && !AIR_NAMES.has(ground.name)) {
        color = colorFor(ground.name)
        blocks++
      }
      // 脚这一层有实体方块：墙、家具、堆起来的方块，压暗叠上去
      if (here && !AIR_NAMES.has(here.name) && here.boundingBox !== 'empty') {
        color = shade(colorFor(here.name), -2)
      }
      canvas.fillRect((dx + radius) * SHOT_SCALE, (dz + radius) * SHOT_SCALE, SHOT_SCALE, SHOT_SCALE, color)
    }
  }

  const marks = []
  for (const entity of Object.values(bot.entities)) {
    if (!entity || entity === bot.entity || !entity.position) continue
    const dx = Math.round(entity.position.x) - cx
    const dz = Math.round(entity.position.z) - cz
    const dy = Math.round(entity.position.y) - cy
    // 同一平面上的才算"在身边"：洞里 60 格下的僵尸画上去只会误导。
    if (Math.abs(dx) > radius || Math.abs(dz) > radius || Math.abs(dy) > 6) continue
    if (bot.entity.position.distanceTo(entity.position) > radius + 6) continue
    const hostile = isHostile(entity)
    const animal = entity.type === 'animal' || entity.kind === 'Passive mobs'
    const color =
      entity.type === 'player' ? MARKER_PLAYER : hostile ? MARKER_HOSTILE : animal ? MARKER_ANIMAL : MARKER_OTHER
    const px = (dx + radius) * SHOT_SCALE + SHOT_SCALE / 2
    const pz = (dz + radius) * SHOT_SCALE + SHOT_SCALE / 2
    canvas.dot(px, pz, 3, color)
    if (marks.length < 12) {
      marks.push({
        name: entity.name,
        type: entity.type,
        dx,
        dz,
        dy,
        distance: Number(bot.entity.position.distanceTo(entity.position).toFixed(1)),
      })
    }
  }

  // 她自己：白色箭头指向朝向（MC 的前方 = (-sin yaw, -cos yaw)）
  const center = radius * SHOT_SCALE + SHOT_SCALE / 2
  const yaw = bot.entity.yaw || 0
  const fx = -Math.sin(yaw)
  const fz = -Math.cos(yaw)
  canvas.triangle(
    [center + fx * 7, center + fz * 7],
    [center - fz * 5 - fx * 3, center + fx * 5 - fz * 3],
    [center + fz * 5 - fx * 3, center - fx * 5 - fz * 3],
    MARKER_SELF,
  )

  return { png: canvas.toPng(), size, blocks, marks, center: { x: cx, y: cy, z: cz } }
}

/** 写日志前把大块 base64 摘掉：截图本身已经落盘，日志里留个字节数就够。 */
function summariseForLog(result) {
  if (!result || typeof result !== 'object' || typeof result.base64 !== 'string') return result
  const { base64, ...rest } = result
  return { ...rest, base64Bytes: Math.floor((base64.length * 3) / 4) }
}

/** 只留最近 SHOT_KEEP 张，失败不影响本次截图。 */
function pruneShots() {
  try {
    const files = fs
      .readdirSync(SHOT_DIR)
      .filter((name) => name.startsWith('shot-') && name.endsWith('.png'))
      .sort()
    for (const stale of files.slice(0, Math.max(0, files.length - SHOT_KEEP))) {
      fs.unlinkSync(path.join(SHOT_DIR, stale))
    }
  } catch (e) {
    console.error('PRUNE_SHOTS', e && e.message ? e.message : String(e))
  }
}

function withTimeout(promise, ms, label, onTimeout) {
  let timer
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => {
      // 超时只 reject 的话，promise 里的寻路还在跑：下一个动作再设目标，就撞出
      // "The goal was changed before it could be completed!"（线上实测）。
      try {
        if (onTimeout) onTimeout()
      } catch {}
      reject(new Error(label + ' timeout after ' + ms + 'ms'))
    }, ms)
  })
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer))
}

/** 停掉寻路与所有移动输入（超时、放弃、被更高的动作抢占时都用它）。 */
function stopPathing() {
  try {
    bot.pathfinder.setGoal(null)
  } catch {}
  try {
    bot.clearControlStates()
  } catch {}
}

// 同一时刻只允许一个寻路目标。goto / goNear / 采掘 / 自主动作都从这里排队，
// 否则两个动作同时 setGoal，先来的那个就报 goal was changed（实测 3 次/分钟）。
let pathQueue = Promise.resolve()
function withPathLock(fn) {
  const run = pathQueue.then(fn, fn)
  pathQueue = run.then(
    () => {},
    () => {},
  )
  return run
}

// 重连只能有一个待触发的定时器：end 与 error 两条路都会到这里，
// 没有去重就会同时连两次（互相踢下线）。
let reconnectTimer = null
function scheduleReconnect() {
  if (inBed) return
  if (reconnectTimer) return
  const delay = Math.min(RECONNECT_BASE_MS * 2 ** reconnectAttempts, RECONNECT_MAX_MS)
  reconnectAttempts += 1
  console.error('RECONNECT_IN', delay + 'ms')
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null
    connect()
  }, delay)
}

function connect() {
  bot = mineflayer.createBot({
    host: HOST, port: PORT, version: VERSION,
    username: USERNAME, auth: 'microsoft', profilesFolder: AUTH_DIR,
    onMsaCode: (d) => console.log('DEVICE_CODE_URL', d.verification_uri, 'DEVICE_CODE', d.user_code),
  })
  bot.loadPlugin(pathfinder)

  bot.once('login', () => {
    status.connected = true
    status.username = bot.username
    status.lastError = null
    const moves = new Movements(bot)
    moves.canDig = false
    moves.allow1by1towers = false
    bot.pathfinder.setMovements(moves)
    // 默认 5 秒对"目标格被占/绕路"这类情况太紧，放宽到 12 秒。
    bot.pathfinder.thinkTimeout = 8000
    // **必须有上限**：mineflayer-pathfinder 默认 searchRadius = -1（不限搜索范围），
    // A* 的 maxCost = 起点估计 + searchRadius。目标在够不着的地方时（铁矿石在山体
    // 里、335 格外的"回家"），搜索空间会无限展开——2026-11-17 21:15/21:16 连着
    // 两次 OOM 就是它：进服后加载的 gather 目标一开跑，堆从 46M 直接冲到 1.79G，
    // 而同一份代码在没有目标时稳在 45–55M。96 格够日常绕路和挖矿，又不会把堆吃满。
    bot.pathfinder.searchRadius = 96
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

  bot.on('death', () => {
    lastEvent = { type: 'death', at: Date.now() }
    deaths.push(Date.now())
    if (deaths.length > 20) deaths.shift()
    // 记下死在哪、谁在打她、手里有没有家伙：以前这里只写一个 null，
    // 365 次死亡全靠猜（2026-11-16 复盘时连"是不是空手"都要从背包倒推）。
    let at = null
    let hostile = null
    let held = null
    try {
      at = pos()
      held = bot.heldItem ? bot.heldItem.name : null
      const target = bot.nearestEntity((e) => isHostile(e) && e.position)
      if (target) {
        hostile = { name: target.name, distance: Math.round(target.position.distanceTo(bot.entity.position) * 10) / 10 }
      }
    } catch {}
    note('death', false, { at, held, hostile })
  })
  bot.on('kicked', (reason) => {
    status.connected = false
    status.lastError = 'kicked: ' + JSON.stringify(reason)
    console.error('KICKED', JSON.stringify(reason))
  })
  bot.on('error', (e) => {
    status.lastError = e && e.message ? e.message : String(e)
    console.error('BOT_ERROR', status.lastError)
    // 认证/网络错误不一定会触发 `end`：客户端可能根本没起来，quit() 也
    // 静默失败。那时候进程会活着但永远不再尝试连接——实测 10 分钟没有任何
    // 重连日志。所以除了 quit，还兜一层"5 秒后仍未连上就自己重排"。
    setTimeout(() => {
      if (status.connected) return
      try { bot.quit() } catch {}
      setTimeout(() => {
        if (!status.connected) scheduleReconnect()
      }, 5000)
    }, 3000)
  })
  bot.on('end', (reason) => {
    status.connected = false
    // viewer 绑在旧 bot 上，浏览器也一起关掉；重连后按需再起。
    closeViewer().catch((e) => console.error('VIEWER_CLOSE', e && e.message ? e.message : String(e)))
    // 被踢/掉线后不要每 15 秒硬撞一次：GriefPrevention 的 anti-spam 会给
    // "太频繁的登录" 记分（LoginCooldownSeconds），服务器那边还有
    // connection-throttle。指数退避到 5 分钟封顶，成功进服就清零。
    console.error('END', JSON.stringify(reason))
    scheduleReconnect()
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
  // tab 列表 = 真正在线的人（含她自己）；带了实体才算"视野内"。
  // 以前只把有实体的算进 players，于是"有几个人在线"永远只报视野里那几位。
  const {
    online,
    nearby: players,
  } = summarisePlayers(
    Object.entries(bot.players).map(([name, entry]) => ({
      name,
      hasEntity: Boolean(entry && entry.entity),
      distance: entry && entry.entity ? entry.entity.position.distanceTo(bot.entity.position) : Number.NaN,
    })),
    bot.username,
  )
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
    online,
    plan: plan ? describePlan(plan) : null,
    players,
    entities: { hostile, passive, items },
    nearestHostile,
    blockBelow: below ? below.name : null,
    blockAt: at ? at.name : null,
    day: dayOf(),
    clock: clockOf(bot.time.timeOfDay),
    nearby: nearbyFacilities(),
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

// ── 执行器能力：造物 / 容器 / 地形 ────────────────────────────────────
// 脑子只说"做什么"，具体怎么抠在这里。每个能力都带超时，失败给出可读错误——
// 错误会进 journal，也会出现在下一张情境卡里。

function itemId(name) {
  return bot.registry.itemsByName[String(name || '').replace(/^minecraft:/, '')] || null
}

function inventoryCount(name) {
  const wanted = String(name || '').replace(/^minecraft:/, '')
  return bot.inventory
    .items()
    .filter((i) => i.name.replace(/^minecraft:/, '') === wanted)
    .reduce((sum, i) => sum + i.count, 0)
}

function inventoryItem(name) {
  const wanted = String(name || '').replace(/^minecraft:/, '')
  if (!wanted) return null
  return bot.inventory.items().find((i) => i.name.replace(/^minecraft:/, '') === wanted) || null
}

/** 附近某类方块；name 可以是数组，返回离得最近的那一块。 */
function findNear(name, maxDistance = 16) {
  const names = Array.isArray(name) ? name : [name]
  const ids = names.map((n) => bot.registry.blocksByName[n]).filter(Boolean).map((b) => b.id)
  if (!ids.length) return null
  return bot.findBlock({ matching: ids, maxDistance })
}

function bedBlockIds() {
  return Object.values(bot.registry.blocksByName)
    .filter((b) => b.name.endsWith('_bed'))
    .map((b) => b.id)
}

function chestBlockIds() {
  return Object.values(bot.registry.blocksByName)
    .filter((b) => b.name === 'chest' || b.name === 'trapped_chest' || b.name === 'barrel')
    .map((b) => b.id)
}

/** 手上有哪块能垫脚的方块（搭桥/搭柱/补路）。 */
function pickBuildingBlock(preferred) {
  if (preferred && inventoryItem(preferred)) return inventoryItem(preferred).name
  for (const name of ['dirt', 'cobblestone', 'oak_planks', 'spruce_planks', 'stone', 'sand', 'oak_log']) {
    const item = inventoryItem(name)
    if (item) return item.name
  }
  const any = bot.inventory.items().find((i) => /(_planks|_log|dirt|cobblestone|stone|sand)$/.test(i.name))
  return any ? any.name : null
}

/** 干净的默认寻路参数（不开挖掘、不搭柱）。 */
function defaultMovements() {
  const moves = new Movements(bot)
  moves.canDig = false
  moves.allow1by1towers = false
  return moves
}

/** 每次寻路前重置 movements：挖过通道之后残留的 canDig/allow1by1towers
 *  会让寻路器认为"得先搭柱子"，短距离也规划不出来，表现为 goto 永远超时。 */
function resetMovements() {
  bot.pathfinder.setMovements(defaultMovements())
}

/**
 * 她被夹在 1 格宽的竖井/通道里了吗：脚那一层和头那一层的四面都是实心。
 *
 * 为什么要单独判：被夹住和"路太远"在错误串上长得一模一样（都是 No path to the
 * goal!），但自救方式相反——路太远该换目标，被夹住只能挖出去。2026-11-14 她
 * 挖隧道进了 1×1 的井里，之后 70 分钟里 169 次 explore 全是 noPath，因为
 * defaultMovements 不许挖。
 *
 * 判据只看四面、不看头顶：她正是从竖井往上挖，头顶早就通了，四面还是墙。
 */
function sealedInside() {
  if (!bot || !bot.entity) return false
  const p = bot.entity.position
  const base = new Vec3(Math.floor(p.x), Math.floor(p.y), Math.floor(p.z))
  return boxedIn((dx, dy, dz) => {
    const block = bot.blockAt(base.offset(dx, dy, dz))
    return Boolean(block) && block.boundingBox !== 'empty'
  })
}

async function goNear(point, range = 3) {
  // 用 pathfinder.goto：它会在到达时 resolve、找不到路时 reject（noPath），
  // 不用自己监听 goal_reached —— 那个事件是全局的，上一轮的到达事件会把
  // 这一轮的 promise 提前 resolve，于是"走到一半就开始放方块"。
  const target = new Vec3(Math.floor(point.x), Math.floor(point.y), Math.floor(point.z))
  // 已经在够得着的范围里就别让寻路器参与：目标格常常就是刚放下的方块，
  // 对寻路器来说是"不可站立的位置"，GoalNear 会在里面空转直到 thinkTimeout。
  const gap = bot.entity.position.distanceTo(target)
  if (gap <= Math.max(1, range - 0.5)) return
  // 比 searchRadius（96）还远两倍以上的目标，A* 结构上就规划不出来：
  // 线上她收到"回家"这类 335 格外的 goto，改 90 秒预算后也只是把 20 秒的
  // 白等拉长到 90 秒（走了 0.2–3.7 格）。这种直接判死，让脑子分几段走。
  if (gap > MAX_WALK_GAP) {
    throw new Error('目标太远（直线 ' + Math.round(gap) + ' 格，单次寻路上限 ' + MAX_WALK_GAP + '），先分几段走')
  }
  // 20 秒只够走 60–70 格。线上那颗脑子会下 335 格外的 goto（"回家"），
  // 用固定 20 秒等于每次都必然超时——2026-11-17 的诊断里就是
  // `目标准星 34,66,-288；出发 -21,76,43；还差 334.8 格`。
  // 按距离放大（每格 0.35 秒，下限 20 秒、上限 90 秒），近处行为不变。
  const budgetMs = Math.min(90_000, Math.max(20_000, 20_000 + (gap - 55) * 350))
  await withPathLock(async () => {
    resetMovements()
    const goal = new goals.GoalNear(target.x, target.y, target.z, range)
    const from = pos()
    try {
      await withTimeout(bot.pathfinder.goto(goal), budgetMs, 'go-near', stopPathing)
    } catch (e) {
      // 超时只说"20 秒没走到"，看不出是路太远还是根本没在动：线上 381 次
      // go-near 超时全是这一句，排查时只能猜。把目标、出发点、实际挪了多少、
      // 还差多远写进错误串（classifyFailure 仍按 "timeout" 归类）。
      const at = pos()
      // 断线时 pos() 会给 null：只退化成"目标 + 位置没拿到"，别让诊断本身抛错。
      const detail =
        at && from
          ? `目标准星 ${target.x},${target.y},${target.z}；` +
            `出发 ${Math.round(from.x)},${Math.round(from.y)},${Math.round(from.z)}；` +
            `走了 ${Math.round(Math.hypot(at.x - from.x, at.y - from.y, at.z - from.z) * 10) / 10} 格；` +
            `还差 ${Math.round(Math.hypot(target.x - at.x, target.y - at.y, target.z - at.z) * 10) / 10} 格`
          : `目标准星 ${target.x},${target.y},${target.z}（当时拿不到她的位置）`
      const message = e && e.message ? e.message : String(e)
      throw new Error(`${message}（${detail}）`)
    }
  })
}

/** 拿在手上并确认服务器已经认：equip 解析 ≠ heldItem 已更新。 */
async function holdItem(name) {
  const wanted = String(name || '').replace(/^minecraft:/, '')
  const item = inventoryItem(wanted)
  if (!item) throw new Error('背包里没有 ' + wanted)
  if (bot.heldItem && bot.heldItem.name.replace(/^minecraft:/, '') === wanted) return bot.heldItem
  await withTimeout(bot.equip(item, 'hand'), 5000, 'equip')
  for (let i = 0; i < 20; i++) {
    if (bot.heldItem && bot.heldItem.name.replace(/^minecraft:/, '') === wanted) return bot.heldItem
    await new Promise((r) => setTimeout(r, 50))
  }
  throw new Error('切换手持物失败：' + wanted)
}

/** 目标点必须在手能够到的地方，否则说清楚"够不到"而不是丢一个底层错误。 */
function assertReach(target) {
  const distance = bot.entity.position.distanceTo(target)
  if (distance > 4.6) {
    throw new Error('够不到 (' + target.x + ',' + target.y + ',' + target.z + ')：还差 ' +
      distance.toFixed(1) + ' 格')
  }
}

/** 在 (x,y,z) 放一块方块：先走到旁边，再找一个相邻的可依附面。 */
async function placeAt(name, x, y, z) {
  const target = new Vec3(Math.floor(x), Math.floor(y), Math.floor(z))
  const existing = bot.blockAt(target)
  if (existing && existing.name === name) return { already: true, placed: name }
  if (existing && existing.boundingBox !== 'empty') throw new Error('目标位置被占：' + existing.name)
  await goNear(target, 3)
  // 不能站在要放方块的那一格上：服务端会拒绝"在玩家身体里放方块"，
  // 报 "the block is still air"。先退开一格再放。
  const feet = bot.entity.position.floored()
  if (feet.x === target.x && feet.z === target.z && Math.abs(feet.y - target.y) <= 1) {
    bot.setControlState('back', true)
    await new Promise((r) => setTimeout(r, 500))
    bot.setControlState('back', false)
    await new Promise((r) => setTimeout(r, 250))
  }
  assertReach(target)
  const faces = [[0, -1, 0], [0, 1, 0], [1, 0, 0], [-1, 0, 0], [0, 0, 1], [0, 0, -1]]
  for (const [dx, dy, dz] of faces) {
    const ref = bot.blockAt(target.offset(dx, dy, dz))
    if (!ref || ref.boundingBox === 'empty') continue
    await holdItem(name)
    await withTimeout(bot.placeBlock(ref, new Vec3(-dx, -dy, -dz)), 8000, 'place')
    return { placed: name, position: { x: target.x, y: target.y, z: target.z } }
  }
  throw new Error('目标位置没有可依附的方块')
}

/** 挖掉指定坐标的那一块（不区分是谁放的）。 */
async function digAt(x, y, z) {
  const block = bot.blockAt(new Vec3(Math.floor(x), Math.floor(y), Math.floor(z)))
  if (!block || block.boundingBox === 'empty') throw new Error('那里没有方块')
  if (block.name === 'bedrock') throw new Error('基岩挖不动')
  await goNear(block.position, 3)
  const name = block.name
  await withTimeout(bot.dig(block), 30000, 'dig')
  return { dug: name, position: { x, y, z } }
}

/** 带挖掘的寻路：能刨开挡路的方块（下矿洞、挖台阶、钻墙）。 */
async function pathWithDigging(x, y, z) {
  const moves = new Movements(bot)
  moves.canDig = true
  moves.allow1by1towers = true
  bot.pathfinder.setMovements(moves)
  try {
    await withTimeout(
      bot.pathfinder.goto(new goals.GoalNear(Math.floor(x), Math.floor(y), Math.floor(z), 2)),
      88000,
      'tunnel',
    )
  } finally {
    // 恢复成干净默认值，而不是"上一个"——上一个可能就是上一次挖掘用的参数。
    resetMovements()
  }
  return { position: pos() }
}

/**
 * 手动走一遍工作台：摆料 → 点产物 → 收进背包。
 *
 * 为什么不用 `bot.craft`：在这套版本上它对 3×3 是"假成功"——窗口能开、材料
 * 也齐，它不报错也不产出（2026-11-19 实测，1×1/2×2 正常）。这里自己点击，
 * 每一步都对着窗口槽位算，宁可报错也不装作做完了。
 */
async function craftWithTable(recipe, table, times = 1) {
  const window = await withTimeout(bot.openBlock(table), 10000, 'open-table')
  const settle = async () => {
    if (typeof bot.waitForTicks === 'function') {
      await bot.waitForTicks(3)
    } else {
      await new Promise((r) => setTimeout(r, 120))
    }
  }
  const click = async (slot, button = 0, mode = 0) => {
    await bot.clickWindow(slot, button, mode)
    await settle()
  }
  try {
    // 上一次失败可能把材料留在了九宫格里，先清干净。
    for (const slot of dirtyGridSlots(window.slots)) {
      await click(slot, 0, 1)
    }
    let made = 0
    for (let round = 0; round < times; round++) {
      const missing = missingIngredients(recipe, window.slots)
      if (!missing.length) {
        // 料齐了：shift 点击产物格，一次把这一轮做出来。
        await click(OUTPUT_SLOT, 0, 1)
        made += 1
        continue
      }
      for (const cell of missing) {
        if (cell.id < 0) continue
        const src = findSourceSlot(window.slots, cell.id)
        if (src < 0) throw new Error('工作台里找不到材料（id ' + cell.id + '）')
        // 左键拿起整叠 → 右键往合成格放一个 → 余下的放回原格。
        for (let n = 0; n < cell.need; n++) {
          await click(src, 0, 0)
          await click(cell.slot, 1, 0)
          await click(src, 0, 0)
        }
      }
      if (!window.slots[OUTPUT_SLOT]) {
        const grid = window.slots.slice(1, 10).map((slot) => (slot ? slot.name + '×' + slot.count : '空'))
        const inventory = bot.inventory.items().filter((i) => /(plank|stick)/.test(i.name)).map((i) => i.name + '×' + i.count)
        throw new Error('工作台没算出产物：格子[' + grid.join(',') + '] 背包[' + inventory.join(',') + ']')
      }
      // 取出产物：左键拿起产物、再左键放进背包空格。
      // shift 点击（mode=1）在这个版本上不可靠，实测取不出来。
      await click(OUTPUT_SLOT, 0, 0)
      const empty = window.slots.findIndex((slot, index) => index >= 10 && !slot)
      if (empty < 0) throw new Error('背包没有空格放产物')
      await click(empty, 0, 0)
      made += 1
    }
    return made
  } finally {
    try { await bot.closeWindow(window) } catch {}
  }
}

async function craftItem(name, count) {
  const item = itemId(name)
  if (!item) throw new Error('不认识的物品：' + name)
  // 满背包时合成出来的东西塞不进去：先腾地方，别让产物掉在地上。
  const freeSlots = typeof bot.inventory.emptySlotCount === 'function' ? bot.inventory.emptySlotCount() : 1
  if (freeSlots < 1) {
    try {
      await makeRoomForLoot()
    } catch {
      // 腾不出格子也先试着合（有的产物会并进已有的堆），失败在下面统一报。
    }
  }
  let table = findNear('crafting_table', 16)
  if (table) {
    try {
      await goNear(table.position, 3)
    } catch {
      // 找到的台子在够不着的地方（她卡在坑里、台子在上层）：不能拿它当能用，
      // 否则后面 craftWithTable 只能干等 windowOpen 超时。
      table = null
    }
  }
  if (!table) {
    // 只有"非得工作台"的配方才值得为它摆一张：2×2 的木板/木棍不需要。
    const withoutTable = bot.recipesFor(item.id, null, 1, null)
    if (!withoutTable.length) {
      // 背包里没有就现做一张（工作台自己是 2×2，不需要工作台）。
      if (!inventoryItem('crafting_table')) await craftItem('crafting_table', 1)
      try {
        table = await placeBlockItem('crafting_table')
      } catch (error) {
        // 1 格深的坑里四面都是实心，摆不下台子：先手挖一格腾位置再摆。
        // 没镐子凿石头慢（一块 8 秒），但总比"永远合不出镐子"强。
        const reason = error && error.message ? error.message : String(error)
        if (!reason.includes('放不下')) throw error
        await digOutTunnel({ maxSteps: 1, escaped: () => false })
        table = await placeBlockItem('crafting_table')
      }
    }
  }
  const recipes = bot.recipesFor(item.id, null, 1, table || null)
  const fallback = recipes.length ? recipes : bot.recipesFor(item.id, null, 1, null)
  if (!fallback.length) throw new Error('合成不了 ' + name + '：材料不够，或需要工作台')
  // 配方表按木种分好几条（橡木镐/金合欢镐…）：挑材料真的在背包里的那一条，
  // 否则会把"拿了做不了的那条"当成功，点完什么都不发生。
  const nameOf = (id) => (bot.registry.items[id] ? bot.registry.items[id].name : '')
  const usable = fallback.filter((candidate) =>
    (candidate.delta || [])
      .filter((d) => d.count < 0)
      .every((d) => inventoryCount(nameOf(d.id)) >= -d.count)
  )
  const recipe = usable[0] || fallback[0]
  // 1×1（比如原木→木板）不需要工作台：为了这种配方硬要走过去，
  // 只会在地形不通时把本来能做的事判成 "no path"。
  const needsTable = Boolean(recipe.requiresTable)
  if (needsTable && !table) throw new Error(name + ' 需要工作台，但附近 16 格内没有')
  if (needsTable && table) await goNear(table.position, 3)
  // bot.craft 的 count 是"做几次配方"，不是"要几个产物"：
  // 说"来 8 块木板"时应该做 2 次（每次 4 块），不是做 8 次。
  const perCraft = Math.max(1, Number(recipe.result && recipe.result.count) || 1)
  const operations = Math.max(1, Math.min(64, Math.ceil(count / perCraft)))
  const before = inventoryCount(name)
  try {
    if (needsTable) {
      // mineflayer 的 bot.craft 在 3×3 上是"假成功"（不报错也不产出），自己点。
      await withTimeout(craftWithTable(recipe, table, operations), 60000, 'craft-table')
    } else {
      await withTimeout(bot.craft(recipe, operations, null), 45000, 'craft')
    }
  } catch (error) {
    // 材料中途用完：已经做出来的算数，别把成功的一半报成失败。
    const made = inventoryCount(name) - before
    if (made > 0) return { crafted: name, count: made, partial: true, table: needsTable }
    throw error
  }
  let made = inventoryCount(name) - before
  // 产出 0 常见于"合成了但没地方放"：腾一次格子再试一次，仍为 0 才报错。
  if (made <= 0) {
    await makeRoomForLoot()
    await withTimeout(
      needsTable ? craftWithTable(recipe, table, operations) : bot.craft(recipe, operations, null),
      60000,
      'craft-retry'
    )
    made = inventoryCount(name) - before
  }
  // 产出 0 就是没做成：以前这里返回 count:0 还报 ok，上层以为合出来了。
  if (made <= 0) throw new Error('合成没有产出：' + name + '（配方需要工作台：' + needsTable + '）')
  return { crafted: name, count: made, table: needsTable }
}

async function smeltItems(inputName, count, fuelName) {
  const furnaceBlock = findNear(['furnace', 'blast_furnace', 'smoker'], 16)
  if (!furnaceBlock) throw new Error('附近没有熔炉')
  const input = inventoryItem(inputName)
  if (!input) throw new Error('背包里没有 ' + inputName)
  const fuel = fuelName ? inventoryItem(fuelName) : null
  const fuelItem = fuel || inventoryItem('coal') || inventoryItem('charcoal') ||
    inventoryItem('oak_planks') || inventoryItem('oak_log')
  if (!fuelItem) throw new Error('没有燃料（煤/木炭/木板/原木）')
  await goNear(furnaceBlock.position, 3)
  const furnace = await bot.openFurnace(furnaceBlock)
  try {
    const wanted = Math.min(count, input.count)
    await furnace.putInput(input.type, null, wanted)
    await furnace.putFuel(fuelItem.type, null, Math.max(1, Math.ceil(wanted / 8)))
    const deadline = Date.now() + 100000  // HTTP 预算 115 秒
    while (Date.now() < deadline) {
      const out = furnace.outputItem()
      if (out && out.count >= wanted) break
      await new Promise((r) => setTimeout(r, 1000))
    }
    const taken = await furnace.takeOutput()
    return { smelted: taken ? taken.name : inputName, count: taken ? taken.count : 0 }
  } finally {
    try { furnace.close() } catch {}
  }
}

async function containerAction(x, y, z, op, itemName, count) {
  const block = bot.blockAt(new Vec3(Math.floor(x), Math.floor(y), Math.floor(z)))
  if (!block || block.boundingBox === 'empty') throw new Error('那里没有方块')
  await goNear(block.position, 3)
  const chest = await bot.openContainer(block)
  try {
    if (op === 'list') {
      return { items: chest.containerItems().map((i) => ({ name: i.name, count: i.count })) }
    }
    const wanted = Math.max(1, Math.min(64, count || 64))
    if (op === 'take') {
      const item = chest.containerItems().find((i) => i.name === itemName)
      if (!item) throw new Error('容器里没有 ' + itemName)
      await chest.withdraw(item.type, null, Math.min(wanted, item.count))
      return { took: itemName, count: Math.min(wanted, item.count) }
    }
    if (op === 'put') {
      const item = inventoryItem(itemName)
      if (!item) throw new Error('背包里没有 ' + itemName)
      await chest.deposit(item.type, null, Math.min(wanted, item.count))
      return { put: itemName, count: Math.min(wanted, item.count) }
    }
    throw new Error('op 只能是 list/take/put')
  } finally {
    try { chest.close() } catch {}
  }
}

/** 把背包里的一件方块放到脚边空地（目标格是空气、下面是实心）。 */
async function placeBlockItem(name) {
  const item = inventoryItem(name)
  if (!item) return null
  const base = bot.entity.position.floored()
  for (const [dx, dz] of [
    [1, 0],
    [-1, 0],
    [0, 1],
    [0, -1],
  ]) {
    const target = base.offset(dx, 0, dz)
    const at = bot.blockAt(target)
    if (!at || at.boundingBox !== 'empty') continue
    const below = bot.blockAt(target.offset(0, -1, 0))
    if (!below || below.boundingBox === 'empty') continue
    await holdItem(name)
    try {
      await withTimeout(bot.placeBlock(below, new Vec3(0, 1, 0)), 6000, 'place-' + name)
    } catch {
      continue
    }
    const placed = bot.blockAt(target)
    if (placed && placed.name === name) return placed
  }
  // 放不下就明说：以前这里返回 null，上层只看到"合成不了"，
  // 真正的原因（1 格深的洞里四面都是墙）被藏起来了。
  throw new Error('放不下 ' + name + '：身边四格都没有能放的平面')
}

/** 附近有箱子（或木桶）就用，没有就自己做一只放下来。 */
async function ensureChest() {
  const found = bot.findBlock({ matching: chestBlockIds(), maxDistance: 24 })
  if (found) return found
  if (!inventoryItem('chest')) {
    // 箱子是 3×3 配方，得有工作台；背包里有就放一只，附近有就直接用。
    let table = findNear('crafting_table', 8)
    if (!table) {
      if (!inventoryItem('crafting_table')) return null
      table = await placeBlockItem('crafting_table')
      if (!table) return null
    }
    try {
      await craftItem('chest', 1)
    } catch {
      return null
    }
  }
  return placeBlockItem('chest')
}

/**
 * 背包快满了就腾地方：找/放一个箱子，把不值钱的存进去。
 *
 * 必须先做这一步，否则 collectBlock 在背包满时会去找箱子，找不到直接抛
 * `There are no defined chest locations!`，采集当场失败（线上每 16 秒一次）。
 */
async function makeRoomForLoot() {
  const free = typeof bot.inventory.emptySlotCount === 'function' ? bot.inventory.emptySlotCount() : 0
  if (free >= 2) return { skipped: true, free }
  let chestError = null
  try {
    const chest = await ensureChest()
    if (!chest) throw new Error('附近没有箱子')
    await goNear(chest.position, 3)
    const box = await bot.openContainer(chest)
    let moved = 0
    try {
      for (const item of pickJunk(bot.inventory.items())) {
        try {
          await box.deposit(item.type, null, item.count)
          moved += item.count
        } catch {
          // 某一种存不进去不该让整趟白跑：继续存下一种。
        }
      }
    } finally {
      try { box.close() } catch {}
    }
    if (moved > 0) return { chest: chest.position, moved }
    chestError = new Error('背包满了，箱子也塞不进去东西')
  } catch (e) {
    chestError = e
  }
  // 箱子指望不上（没有、够不着、也是满的）就丢地上的垃圾换格子：
  // 2026-11-19 她就是 36 格塞满砾石/花岗岩，采集一直报「背包满了，箱子也塞不进去东西」。
  const dropped = await dropJunkForRoom(2)
  if (dropped > 0) return { dropped, chestError: chestError && chestError.message }
  throw chestError || new Error('背包满了，腾不出地方')
}

/**
 * 把垃圾丢在地上换空格：只丢 `pickJunk` 认的那几类（圆石/土/砾石/腐肉…），
 * 工具、食物、矿石、木头、火把一概不动。
 */
async function dropJunkForRoom(need = 2) {
  let dropped = 0
  const free = () => (typeof bot.inventory.emptySlotCount === 'function' ? bot.inventory.emptySlotCount() : 0)
  // keep=0：紧迫时连"每种留一组"也不留。她 36 格是十几种垃圾各占一格，
  // 按默认 keep=1 算出来能丢的是 0，于是"腾地方"永远腾不出来。
  for (const item of pickJunk(bot.inventory.items(), { keep: 0 })) {
    if (free() >= need) break
    try {
      await withTimeout(bot.toss(item.type, null, item.count), 5000, 'drop-junk')
      dropped += item.count
      note('drop_junk', true, { item: item.name, count: item.count })
    } catch {
      // 丢不出去就试下一种。
    }
  }
  return dropped
}

async function giveTo(playerName, itemName, count) {
  const target = bot.players[playerName]
  if (target && !target.entity) {
    throw new Error(playerName + ' 在线但不在视野内（没加载实体，先靠近他）')
  }
  if (!target) throw new Error('没有叫 ' + playerName + ' 的在线玩家')
  const item = inventoryItem(itemName)
  if (!item) throw new Error('背包里没有 ' + itemName)
  await goNear(target.entity.position, 2)
  await withTimeout(bot.lookAt(target.entity.position.offset(0, 1.2, 0)), 5000, 'look')
  const n = Math.min(Math.max(1, count || 1), item.count)
  await withTimeout(bot.toss(item.type, null, n), 8000, 'give')
  return { gave: itemName, count: n, to: playerName }
}

/**
 * 现在这张床能不能睡。白天点床服务端不理，mineflayer 只会等 3 秒再抛
 * `bot is not sleeping`——线上 19 次 sleep 失败里大部分就是这么白等的。
 */
function canSleepNow() {
  if (!bot || !bot.time) return true
  return canSleep({ timeOfDay: bot.time.timeOfDay, thunder: Boolean(bot.thunderState > 0) })
}

// 刚试过睡不了就别马上再试：夜里 `there are monsters nearby` / `bot is not sleeping`
// 会连着刷（线上 19 次失败里多数是成对出现，间隔 20 秒）。
let sleepBlockedUntil = 0

async function sleepInBed() {
  if (Date.now() < sleepBlockedUntil) {
    throw new Error('刚试过睡不了，等一会儿再睡')
  }
  if (!canSleepNow()) {
    // 明确说"现在睡不了"（classifyFailure 把「睡不了」归 ENV），
    // 直接换别的活，而不是白等 3 秒再记一次失败。
    throw new Error('现在是白天，睡不了，等天黑或雷雨')
  }
  let bed = bot.findBlock({ matching: bedBlockIds(), maxDistance: 16 })
  if (!bed) {
    // 她背包里常备床（两张 white_bed），但以前从来不放下来，于是每条「睡觉」
    // 都变成 `附近没有床` 失败——夜里就这么空着手在野外跟僵尸耗。
    const item = bot.inventory.items().find((i) => i.name.endsWith('_bed'))
    if (!item) throw new Error('附近没有床，背包里也没有')
    bed = await placeBlockItem(item.name)
    if (!bed) throw new Error('附近没有床，床也没地方放')
    note('bed_placed', true, { bed: bed.name, at: { x: bed.position.x, y: bed.position.y, z: bed.position.z } })
  }
  await goNear(bed.position, 2)
  try {
    await withTimeout(bot.sleep(bed), 20000, 'sleep')
  } catch (e) {
    // 床被占 / 有怪 / 服务端没回 sleep 事件：两分钟内别再试同一张床。
    sleepBlockedUntil = Date.now() + 120_000
    throw e
  }
  sleepBlockedUntil = 0
  return { sleeping: true, bed: bed.name }
}

async function fishOnce() {
  const rod = bot.inventory.items().find((i) => i.name.endsWith('fishing_rod'))
  if (!rod) throw new Error('背包里没有钓竿')
  const before = bot.inventory.items().reduce((sum, i) => sum + i.count, 0)
  await holdItem(rod.name)
  await withTimeout(bot.fish(), 60000, 'fish')
  const after = bot.inventory.items().reduce((sum, i) => sum + i.count, 0)
  const gained = after - before
  return { fished: true, gained }
}

async function mountEntity(name) {
  const rideable = /(boat|raft|minecart|horse|donkey|mule|pig|strider|camel|llama|skeleton_horse|zombie_horse)/
  const target = Object.values(bot.entities).find((e) => {
    if (!e || e === bot.entity || !e.position) return false
    if (e.position.distanceTo(bot.entity.position) > 8) return false
    if (name) return e.name === name
    return rideable.test(String(e.name || ''))
  })
  if (!target) throw new Error('附近没有可骑的（船/马/矿车/猪/骆驼）')
  await goNear(target.position, 2)
  await withTimeout(bot.mount(target), 15000, 'mount')
  return { mounted: target.name }
}

async function plantCrop(cropName, x, y, z) {
  const seed = inventoryItem(cropName)
  if (!seed) throw new Error('背包里没有 ' + cropName)
  let soil = null
  if (Number.isFinite(x) && Number.isFinite(y) && Number.isFinite(z)) {
    soil = bot.blockAt(new Vec3(Math.floor(x), Math.floor(y), Math.floor(z)))
  } else {
    soil = findNear('farmland', 8) || findNear(['dirt', 'grass_block'], 6)
  }
  if (!soil) throw new Error('附近没有可种的地（耕地/泥土/草方块）')
  await goNear(soil.position, 3)
  if (soil.name !== 'farmland') {
    const hoe = bot.inventory.items().find((i) => i.name.endsWith('_hoe'))
    if (!hoe) throw new Error('这块地要先用锄头翻：背包里没有锄头')
    await holdItem(hoe.name)
    await withTimeout(bot.activateBlock(soil), 8000, 'till')
    await new Promise((r) => setTimeout(r, 400))
    soil = bot.blockAt(soil.position)
    if (!soil || soil.name !== 'farmland') throw new Error('翻地失败：' + (soil ? soil.name : '?') )
  }
  const above = bot.blockAt(soil.position.offset(0, 1, 0))
  if (above && above.boundingBox !== 'empty') throw new Error('耕地上方被占：' + above.name)
  await holdItem(seed.name)
  await withTimeout(bot.placeBlock(soil, new Vec3(0, 1, 0)), 8000, 'plant')
  return { planted: cropName, position: { x: soil.position.x, y: soil.position.y, z: soil.position.z } }
}

async function pillarUp(height, blockName) {
  const name = pickBuildingBlock(blockName)
  if (!name) throw new Error('背包里没有能垫脚的方块')
  let done = 0
  for (let i = 0; i < Math.max(1, Math.min(16, height)); i++) {
    const below = bot.blockAt(bot.entity.position.offset(0, -1, 0))
    if (!below || below.boundingBox === 'empty') throw new Error('脚下没有可依附的方块')
    await holdItem(name)
    bot.setControlState('jump', true)
    await new Promise((r) => setTimeout(r, 260))
    try {
      await withTimeout(bot.placeBlock(below, new Vec3(0, 1, 0)), 6000, 'pillar')
      done++
    } catch (e) {
      bot.setControlState('jump', false)
      throw new Error('垫脚失败：' + (e && e.message ? e.message : e))
    } finally {
      bot.setControlState('jump', false)
      await new Promise((r) => setTimeout(r, 200))
    }
  }
  return { pillar: done, block: name }
}

async function bridgeForward(length, blockName) {
  const name = pickBuildingBlock(blockName)
  if (!name) throw new Error('背包里没有能铺路的方块')
  let laid = 0
  for (let i = 0; i < Math.max(1, Math.min(16, length)); i++) {
    const yaw = bot.entity.yaw
    const dx = -Math.sin(yaw)
    const dz = -Math.cos(yaw)
    const ahead = bot.entity.position.offset(dx, -1, dz).floored()
    const block = bot.blockAt(ahead)
    if (!block || block.boundingBox === 'empty') {
      await holdItem(name)
      // 找脚下前面那一块当依附面
      const ref = bot.blockAt(bot.entity.position.offset(0, -1, 0).floored())
      if (ref) {
        try {
          await withTimeout(bot.placeBlock(ref, new Vec3(Math.round(dx), 0, Math.round(dz))), 6000, 'bridge')
          laid++
        } catch {}
      }
    }
    bot.setControlState('forward', true)
    await new Promise((r) => setTimeout(r, 350))
    bot.setControlState('forward', false)
    await new Promise((r) => setTimeout(r, 120))
  }
  return { bridge: laid, block: name }
}

// 附近设施：卡里要告诉她有没有工作台/熔炉/箱子/床/水，否则她不知道能做什么。
let nearbyCache = { at: 0, value: [] }
function nearbyFacilities() {
  const now = Date.now()
  if (now - nearbyCache.at < 5000) return nearbyCache.value
  const found = []
  if (findNear('crafting_table', 8)) found.push('crafting_table')
  if (findNear(['furnace', 'blast_furnace', 'smoker'], 8)) found.push('furnace')
  if (findNear(['chest', 'trapped_chest', 'barrel'], 8)) found.push('chest')
  if (bot.findBlock({ matching: bedBlockIds(), maxDistance: 8 })) found.push('bed')
  if (findNear(['water', 'lava'], 8)) found.push('water')
  nearbyCache = { at: now, value: found }
  return found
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
      await withPathLock(async () => {
        resetMovements()
        await withTimeout(bot.pathfinder.goto(new goals.GoalBlock(x, y, z)), 60000, 'goto', stopPathing)
      })
      setActivity('走到 (' + x + ',' + y + ',' + z + ')')
      return { position: pos() }
    }
    case 'follow': {
      const target = String(a.player || '')
      const p = bot.players[target]
      // tab 列表里有、但没有实体 = 在线却在视野外（实测 wiseman_python 在 114 格外
      // 就报过"player not found"，看着像人不存在，其实是跟不上）
      if (p && !p.entity) {
        throw new Error(target + ' 在线但不在视野内（没加载实体，先靠近他/等他过来）')
      }
      if (!p) throw new Error('没有叫 ' + target + ' 的在线玩家')
      const dist = Math.max(1, Math.min(8, Number(a.distance || 3)))
      // 跟随是持久目标：先停掉正在跑的路径，再（在锁里）挂上新目标
      stopPathing()
      await withPathLock(async () => {
        bot.pathfinder.setGoal(new goals.GoalFollow(p.entity, dist), true)
      })
      setActivity('跟着 ' + target)
      return { following: target, distance: dist }
    }
    case 'teleport': {
      // 需要 LuckPerms 的 minecraft.command.tp（服务器侧已给她）。只能在主人私聊触发
      // （surf 侧把 tp 归成写工具），不会在群聊里被使唤着乱飞。
      const player = String(a.player || '').trim()
      const x = Number(a.x)
      const y = Number(a.y)
      const z = Number(a.z)
      let command
      if (player) {
        if (!/^[A-Za-z0-9_]{1,16}$/.test(player)) throw new Error('player 必须是 1–16 位字母数字下划线')
        command = '/tp ' + player
      } else {
        if (![x, y, z].every((v) => Number.isFinite(v))) throw new Error('要给 player，或 x/y/z 三个数')
        if (Math.abs(x) > 30_000_000 || Math.abs(z) > 30_000_000 || y < -64 || y > 320) {
          throw new Error('坐标超出世界范围')
        }
        command = '/tp ' + Math.round(x) + ' ' + Math.round(y) + ' ' + Math.round(z)
      }
      // 服务器上装了 Essentials，它把 /tp 覆盖成了自己的实现（没给权限就直接拒：
      // 日志里是 "Essentials: yunxi4869 was denied access to command"）。
      // 用 minecraft: 命名空间绕过插件覆盖，拿原版命令；再退到 Essentials 的写法。
      const attempts = player
        ? ['/minecraft:tp ' + player, '/tp ' + player]
        : ['/minecraft:tp ' + x + ' ' + y + ' ' + z, '/tppos ' + x + ' ' + y + ' ' + z]
      const before = pos()
      for (const candidate of attempts) {
        bot.chat(candidate)
        await new Promise((r) => setTimeout(r, 900))
        const now = pos()
        if (now && before && Math.hypot(now.x - before.x, now.z - before.z) > 0.5) {
          return { command: candidate, before, after: now }
        }
      }
      throw new Error(
        '传送命令都被服务器拒了（原版 minecraft.command.tp / Essentials essentials.tp 都没生效）',
      )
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
      // 同上：背包满了 collectBlock 会去找箱子，找不到就抛。
      const room = await makeRoomForLoot()
      if (room && room.moved) note('stash', true, { moved: room.moved, chest: room.chest })
      const found = bot.findBlocks({ matching: id.id, maxDistance: Number(a.radius || 32), count })
      if (!found.length) throw new Error('no ' + name + ' nearby')
      const dug = []
      for (const p of found) {
        const b = bot.blockAt(p)
        if (!b) continue
        // 和 gather 一样绕开 collectBlock：它自己会再算一次路，是堆炸掉的主嫌。
        await goNear(b.position, 2)
        await withTimeout(bot.dig(b), 20000, 'mine')
        dug.push({ x: p.x, y: p.y, z: p.z, name: b.name })
        if (dug.length >= count) break
      }
      return { mined: dug }
    }
    case 'place': {
      const name = String(a.block || '')
      if (!name) throw new Error('block required')
      const x = Number(a.x), y = Number(a.y), z = Number(a.z)
      if (![x, y, z].every(Number.isFinite)) throw new Error('x,y,z required')
      setActivity('放置 ' + name)
      return await placeAt(name, x, y, z)
    }
    case 'attack': {
      const target = String(a.entity || a.player || '')
      const e = Object.values(bot.entities).find((x) => x !== bot.entity && (x.name === target || x.username === target))
      if (!e) throw new Error('entity not found: ' + target)
      const now = Date.now()
      activeBlacklist(attackBlacklist, now)
      const dist = e.position.distanceTo(bot.entity.position)
      const verdict = decideCombat({
        hp: bot.health,
        distance: dist,
        kind: e.kind,
        targeted: Boolean(e.target && e.target === bot.entity),
        blacklistedUntil: (attackBlacklist.get(target) || {}).until || 0,
        now,
      })
      if (verdict === 'ignore') {
        throw new Error(
          target + ' 在 ' + Math.round(dist) + ' 格外，现在不值得追（血 ' + Math.round(bot.health) +
            '/20；刚打不动的目标会先搁置一分钟）',
        )
      }
      if (verdict === 'flee' || shouldFlee({ hp: bot.health, distance: dist })) {
        // 血太少：朝反方向退，不硬拼
        const away = fleeTarget({ from: bot.entity.position, threat: e.position, distance: 4 })
        await withPathLock(async () => {
          resetMovements()
          await withTimeout(
            bot.pathfinder.goto(new goals.GoalNear(Math.round(away.x), Math.round(away.y), Math.round(away.z), 2)),
            12000,
            'flee',
            stopPathing,
          ).catch(() => {})
        })
        return { fled: target, health: bot.health }
      }
      const times = Math.max(1, Math.min(30, Number(a.times || 1)))
      setActivity('打 ' + target)
      for (let i = 0; i < times; i++) {
        try {
          await goNear(e.position, 2)
        } catch (err) {
          // 走不过去就别再试同一只：进黑名单，让她换个做法
          noteAttackFailure(attackBlacklist, target, Date.now())
          throw new Error(
            '走不到 ' + target + ' 身边（' + (err && err.message ? err.message : err) + '），先别追这只了',
          )
        }
        await withTimeout(bot.attack(e), 5000, 'attack')
        await new Promise((r) => setTimeout(r, 600))
      }
      attackBlacklist.delete(target)
      return { attacked: target, times, type: e.type }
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
      const kind = String(a.kind || 'gather')
      const note = String(a.note || '').slice(0, 120)
      const xyz = [Number(a.x), Number(a.y), Number(a.z)]
      const hasXyz = xyz.every(Number.isFinite)
      if (kind === 'gather') {
        const block = String(a.block || '')
        if (!block) throw new Error('block required')
        setGoal({ kind, block, count: Math.max(1, Math.min(256, Number(a.count || 16))), done: 0, note })
        return { goal }
      }
      if (kind === 'build') {
        const block = String(a.block || '')
        if (!block) throw new Error('block required')
        if (!hasXyz) throw new Error('x,y,z required')
        const w = Math.max(1, Math.min(12, Number(a.w || 5)))
        const d = Math.max(1, Math.min(12, Number(a.d || 5)))
        const h = Math.max(1, Math.min(6, Number(a.h || 3)))
        const door = a.door !== false
        const plan = buildPlan(block, xyz[0], xyz[1], xyz[2], w, d, h, door)
        if (plan.length > 400) throw new Error('太大了：' + plan.length + ' 块，控制在 400 块以内')
        setGoal({
          kind, block, x: xyz[0], y: xyz[1], z: xyz[2], w, d, h, door,
          total: plan.length, placed: 0, note,
        })
        return { goal }
      }
      if (kind === 'tunnel') {
        if (!hasXyz) throw new Error('x,y,z required')
        setGoal({ kind, x: xyz[0], y: xyz[1], z: xyz[2], note })
        return { goal }
      }
      if (kind === 'farm') {
        const crop = String(a.crop || a.block || '')
        if (!crop) throw new Error('crop required')
        const size = Math.max(1, Math.min(6, Number(a.size || 3)))
        setGoal({
          kind, crop, size,
          x: hasXyz ? xyz[0] : null,
          y: hasXyz ? xyz[1] : null,
          z: hasXyz ? xyz[2] : null,
          done: 0, total: size * size, note,
        })
        return { goal }
      }
      throw new Error('不认识的 goal kind：' + kind + '（gather/build/tunnel/farm）')
    }
    case 'craft': {
      const name = String(a.item || '')
      if (!name) throw new Error('item required')
      setActivity('合成 ' + name)
      return await craftItem(name, Math.max(1, Math.min(64, Number(a.count || 1))))
    }
    case 'smelt': {
      const input = String(a.input || a.item || '')
      if (!input) throw new Error('input required')
      setActivity('熔炼 ' + input)
      return await smeltItems(input, Math.max(1, Math.min(64, Number(a.count || 1))),
        a.fuel ? String(a.fuel) : '')
    }
    case 'dig': {
      const x = Number(a.x), y = Number(a.y), z = Number(a.z)
      if (![x, y, z].every(Number.isFinite)) throw new Error('x,y,z required')
      setActivity('挖 (' + x + ',' + y + ',' + z + ')')
      return await digAt(x, y, z)
    }
    case 'tunnel': {
      const x = Number(a.x), y = Number(a.y), z = Number(a.z)
      if (![x, y, z].every(Number.isFinite)) throw new Error('x,y,z required')
      setActivity('挖通道去 (' + x + ',' + y + ',' + z + ')')
      return await pathWithDigging(x, y, z)
    }
    case 'container': {
      const x = Number(a.x), y = Number(a.y), z = Number(a.z)
      if (![x, y, z].every(Number.isFinite)) throw new Error('x,y,z required')
      const op = String(a.op || 'list')
      setActivity('翻容器')
      return await containerAction(x, y, z, op, String(a.item || ''), Number(a.count || 0))
    }
    case 'give': {
      const player = String(a.player || '')
      const item = String(a.item || '')
      if (!player || !item) throw new Error('player/item required')
      setActivity('给 ' + player + ' ' + item)
      return await giveTo(player, item, Number(a.count || 1))
    }
    case 'sleep': {
      setActivity('睡觉')
      return await sleepInBed()
    }
    case 'wake': {
      // 没睡着的时候 bot.wake() 会抛 "already awake"——调用方只是想确保她是醒的，
      // 这不是错误，也不该让一个 HTTP 请求变成进程崩溃。
      if (!bot.isSleeping) return { woke: false, alreadyAwake: true }
      bot.wake()
      setActivity('起床')
      return { woke: true }
    }
    case 'fish': {
      setActivity('钓鱼')
      return await fishOnce()
    }
    case 'mount': {
      return await mountEntity(a.entity ? String(a.entity) : '')
    }
    case 'dismount': {
      bot.dismount()
      setActivity('下坐骑')
      return { dismounted: true }
    }
    case 'plant': {
      const crop = String(a.crop || a.seed || '')
      if (!crop) throw new Error('crop required')
      setActivity('种 ' + crop)
      return await plantCrop(crop, Number(a.x), Number(a.y), Number(a.z))
    }
    case 'walk': {
      // 诊断用：直接按住前进 N 毫秒，看物理到底有没有把她挪动。
      const before = { ...pos() }
      bot.setControlState('forward', true)
      await new Promise((r) => setTimeout(r, Math.max(200, Math.min(3000, Number(a.ms || 1000)))))
      bot.setControlState('forward', false)
      const after = { ...pos() }
      return { before, after, moved: before.x !== after.x || before.z !== after.z,
        physics: bot.physicsEnabled, control: { ...bot.controlState } }
    }
    case 'screenshot': {
      // 主人问"你在干嘛 / 你现在什么样"时用。
      // mode=view（默认）：她眼睛看到的第一人称画面；mode=map：俯视地形图。
      const mode = String(a.mode || 'view') === 'map' ? 'map' : 'view'
      const radius = Math.max(4, Math.min(24, Number(a.radius || 16)))
      let shot
      if (mode === 'view') {
        // 先用真实材质（prismarine-viewer + headless Chromium）；这套依赖是可选的，
        // 装不上/起不来/超时都退回自带的体素光线投射，绝不让截图把回合卡死。
        // 默认走自带光线投射：真实材质那套已经能跑，但 prismarine-viewer 在
        // 1.21.4 上渲染出来的区块几何是错的（方块飘在天上），先不让它当默认。
        // 想试就传 engine=viewer 或设 VIEWER_ENGINE=viewer。
        const engineWanted = String(a.engine || process.env.VIEWER_ENGINE || 'raycast')
        if (engineWanted !== 'raycast') {
          try {
            const hi = await withTimeout(viewerScreenshot(bot), 45000, 'viewer')
            shot = {
              ...(await renderView()),
              png: hi.png,
              size: { width: hi.width, height: hi.height },
              kind: 'view',
              engine: 'viewer',
            }
          } catch (e) {
            console.error('VIEWER_FALLBACK', e && e.message ? e.message : String(e))
            shot = { ...(await renderView()), kind: 'view', engine: 'raycast' }
          }
        } else {
          shot = { ...(await renderView()), kind: 'view', engine: 'raycast' }
        }
      } else {
        shot = { ...renderShot(radius), kind: 'map', engine: 'map' }
      }
      fs.mkdirSync(SHOT_DIR, { recursive: true })
      const file = path.join(SHOT_DIR, `shot-${shot.kind}-${Date.now()}.png`)
      fs.writeFileSync(file, shot.png, { mode: 0o644 })
      pruneShots()
      setActivity(mode === 'map' ? '拍身边的俯视图' : '拍眼前看到的')
      const out = {
        path: file,
        mode: shot.kind,
        engine: shot.engine,
        width: shot.size.width,
        height: shot.size.height,
        bytes: shot.png.length,
        radius: mode === 'map' ? radius : VIEW_RADIUS,
        blocks: shot.blocks,
        base64: shot.png.toString('base64'),
      }
      if (mode === 'map') {
        out.center = shot.center
        out.entities = shot.marks
      } else {
        out.eye = shot.eye
        out.yaw = shot.yaw
        out.pitch = shot.pitch
        out.night = shot.night
      }
      return out
    }
    case 'plan': {
      // 模型给一份 3–6 步的计划；校验与规整在 plan.js（脏步骤会被丢掉）。
      if (a.clear) {
        plan = null
        planStepIndex = null
        persistPlan()
        setActivity('放下计划')
        return { cleared: true }
      }
      const created = createPlan(a.steps, { now: Date.now(), source: 'brain' })
      if (!created) throw new Error('计划为空或每一步都不合法（kind 只能是 gather/build/tunnel/farm/goto/explore/sleep/craft）')
      plan = created
      planStepIndex = null
      // 新计划立刻接管：手上的 goal 先放下，否则计划要等旧目标做完才动
      goal = null
      goalFailures = 0
      saveGoal(null)
      persistPlan()
      note('plan_set', true, { plan: describePlan(plan) })
      setActivity('按计划来')
      return { plan: describePlan(plan), steps: plan.steps.length }
    }
    case 'viewer_status': {
      // 只读诊断：prismarine-viewer / Chromium 装没装、跑没跑、上次为什么失败。
      return viewerStatus()
    }
    case 'debug_path': {
      // 诊断用：寻路到底卡在哪。返回寻路器算出来的路径与运行环境。
      resetMovements()
      const target = [Number(a.x), Number(a.y), Number(a.z)]
      const goal = new goals.GoalNear(target[0], target[1], target[2], 2)
      const started = Date.now()
      let path = null
      let error = null
      try {
        path = bot.pathfinder.getPathTo(bot.pathfinder.movements, goal, 5000)
      } catch (e) {
        error = e && e.message ? e.message : String(e)
      }
      const elapsed = Date.now() - started
      const entity = bot.entity || {}
      return {
        elapsed_ms: elapsed,
        error,
        path_status: path ? path.status : null,
        path_len: path && path.path ? path.path.length : null,
        on_ground: entity.onGround,
        velocity: entity.velocity ? { x: entity.velocity.x, y: entity.velocity.y, z: entity.velocity.z } : null,
        yaw: entity.yaw,
        position: pos(),
        movements: {
          canDig: bot.pathfinder.movements.canDig,
          allow1by1towers: bot.pathfinder.movements.allow1by1towers,
          canOpenDoors: bot.pathfinder.movements.canOpenDoors,
          blocksToAvoid: bot.pathfinder.movements.blocksToAvoid
            ? bot.pathfinder.movements.blocksToAvoid.size
            : null,
        },
        entity_count: Object.keys(bot.entities || {}).length,
        pathfinder_think_timeout: bot.pathfinder.thinkTimeout,
      }
    }
    case 'debug_craft': {
      // 诊断用：3×3 的合成为什么"假成功"。直接调 bot.craft 一次，把配方、
      // 产物前后数量、窗口类型原样带回来，不猜。
      const wanted = String(a.item || 'wooden_pickaxe')
      const item = itemId(wanted)
      if (!item) throw new Error('不认识的物品：' + wanted)
      let table = findNear('crafting_table', 16)
      let placedAt = null
      if (!table && inventoryItem('crafting_table')) {
        const block = await placeBlockItem('crafting_table')
        table = block || null
        placedAt = block && block.position ? block.position : null
      }
      const recipes = bot.recipesFor(item.id, null, 1, table || null)
      const nameOf = (id) => (bot.registry.items[id] ? bot.registry.items[id].name : 'id:' + id)
      const describe = (recipe) =>
        (recipe.delta || []).map((d) => nameOf(d.id) + (d.count < 0 ? '×' + -d.count : '←' + d.count)).join(' + ')
      const usable = recipes.filter((recipe) =>
        (recipe.delta || [])
          .filter((d) => d.count < 0)
          .every((d) => inventoryCount(nameOf(d.id)) >= -d.count)
      )
      const before = inventoryCount(wanted)
      const out = {
        table: table && table.position ? table.position : null,
        placedAt,
        recipeCount: recipes.length,
        requiresTable: recipes.length ? Boolean(recipes[0].requiresTable) : null,
        shapes: recipes.map((r) => JSON.stringify(r.inShape)),
        recipes: recipes.map(describe),
        usable: usable.map(describe),
        before,
        windowBefore: bot.currentWindow ? bot.currentWindow.type : null,
      }
      // 先看看工作台窗口到底能不能打开、里面是不是 3×3 的合成格。
      try {
        const opened = await withTimeout(bot.openBlock(table), 8000, 'debug-open')
        out.window = {
          type: opened.type,
          slots: opened.slots ? opened.slots.length : null,
          crafting: opened.crafting ? { result: Boolean(opened.crafting.resultSlot) } : null,
        }
        try { await bot.closeWindow(opened) } catch {}
      } catch (e) {
        out.openError = e && e.message ? e.message : String(e)
      }
      if (usable.length) {
        try {
          await withTimeout(bot.craft(usable[0], 1, usable[0].requiresTable ? table : null), 30000, 'debug-craft')
        } catch (e) {
          out.error = e && e.message ? e.message : String(e)
        }
      } else {
        out.error = '没有材料齐全的配方'
      }
      out.after = inventoryCount(wanted)
      out.windowAfter = bot.currentWindow ? bot.currentWindow.type : null
      out.materials = bot.inventory.items()
        .filter((i) => /(plank|stick|log)$/.test(i.name))
        .map((i) => i.name + '×' + i.count)
      return out
    }
    case 'pillar': {
      return await pillarUp(Number(a.height || 4), a.block ? String(a.block) : '')
    }
    case 'bridge': {
      return await bridgeForward(Number(a.length || 4), a.block ? String(a.block) : '')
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

// 停服务（systemctl restart/stop）时先把 Chromium 关掉再退出：
// 不然子进程留在那儿，端口 3007 一直被占，下次启动的 viewer 会 EADDRINUSE。
for (const signal of ['SIGTERM', 'SIGINT']) {
  process.on(signal, () => {
    console.error('SHUTDOWN', signal)
    Promise.race([closeViewer(), new Promise((resolve) => setTimeout(resolve, 3000))])
      .catch(() => {})
      .finally(() => process.exit(0))
  })
}

// 一个坏请求不能让整只 bot 陪葬：任何未捕获的错误都只记一行日志。
process.on('unhandledRejection', (reason) => {
  console.error('UNHANDLED_REJECTION', reason && reason.message ? reason.message : String(reason))
})
process.on('uncaughtException', (error) => {
  console.error('UNCAUGHT_EXCEPTION', error && error.stack ? error.stack.split('\n')[0] : String(error))
})

async function handle(req, res) {
  const auth = req.headers.authorization || ''
  if (auth !== 'Bearer ' + API_TOKEN) return json(res, 401, { ok: false, error: 'unauthorized' })

  if (req.method === 'GET' && req.url === '/health') return json(res, 200, { ok: true, status })
  if (req.method === 'GET' && req.url === '/state') return json(res, 200, summary())
  if (req.method === 'POST' && req.url === '/action') {
    let body = {}
    try {
      body = await readBody(req)
      const result = await doAction(body)
      note(body.action, true, summariseForLog(result))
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
}

const server = http.createServer((req, res) => {
  handle(req, res).catch((error) => {
    console.error('HTTP_HANDLER_ERROR', error && error.message ? error.message : String(error))
    try {
      if (!res.headersSent) json(res, 500, { ok: false, error: 'internal' })
    } catch {}
  })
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

// 打不动的目标（走过去超时/够不着）在这里封一段时间，避免每轮都重试同一只怪。
const attackBlacklist = new Map()

async function reflex() {
  if (!bot || !bot.entity || !status.connected || eating) return
  const me = bot.entity
  const now = Date.now()
  // 先把"身边有没有威胁"算出来，再决定要不要因为 busy 而跳过。
  // 以前是 `busy > 0 && health > 8` 就直接 return，于是她一边寻路/砍树一边被
  // 僵尸贴着打，全程不还手也不跑——2026-11-16 三次死亡里两次是僵尸在 0.9 格。
  const nearest = bot.nearestEntity(
    (e) => isHostile(e) && e.position.distanceTo(me.position) <= 8,
  )
  const dist = nearest ? nearest.position.distanceTo(me.position) : Infinity
  // 远程怪同样要能打断：骷髅 16 格就放箭，不打断的话她还在砍树挨射。
  const shooter = bot.nearestEntity(
    (e) => isHostile(e) && isRangedHostile(e.name) && e.position.distanceTo(me.position) <= 16,
  )
  const shooterDist = shooter ? shooter.position.distanceTo(me.position) : Infinity
  // 贴脸近战、或者被远程怪瞄着且血不多：都算威胁，要能打断正在进行的动作。
  const threatened = isThreatened({ hp: bot.health, meleeDistance: dist, shooterDistance: shooterDist })
  const emergency = bot.health <= 8 || threatened
  if (busy > 0 && !emergency) return

  if (!eating && bot.food <= 16 && now - lastEatAt > 5000) {
    const food = pickFood(bot.inventory.items(), bot.registry && bot.registry.foodsByName)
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

  // 远程怪先处理：骷髅 16 格就能放箭，而下面那段只扫 8 格内的怪，
  // 于是她站在那儿挨射、血一路掉到 4 都没反应（2026-11-16 实录）。
  if (
    shooter &&
    shouldFleeRanged({ hp: bot.health, distance: shooterDist, ranged: true })
  ) {
    const away = fleeTarget({ from: me.position, threat: shooter.position, distance: 6 })
    try { await bot.lookAt(away) } catch {}
    bot.setControlState('forward', true)
    bot.setControlState('sprint', true)
    setTimeout(() => { try { bot.clearControlStates() } catch {} }, 1500)
    if (now - lastReflexLog > 8000) {
      lastReflexLog = now
      note('reflex_flee', true, {
        target: shooter.name,
        ranged: true,
        health: bot.health,
        distance: Math.round(shooter.position.distanceTo(me.position) * 10) / 10,
      })
    }
    return
  }

  // nearest / dist 在上面就算好了（要用来决定能不能因为 busy 跳过）。
  if (!nearest) return

  // 低血先脱离：朝反方向跑一小段。
  const weapon = bestWeapon()
  const armed = Boolean(weapon)
  // 血少、或者手里没剑：先脱离。空手跟僵尸换血是必输的——线上 365 次死亡里
  // 180 次最后一个动作就是空手贴脸 `reflex_fight`。
  if (shouldReflexFlee({ hp: bot.health, distance: dist, armed })) {
    const away = fleeTarget({ from: me.position, threat: nearest.position, distance: 4 })
    try { await bot.lookAt(away) } catch {}
    bot.setControlState('forward', true)
    bot.setControlState('sprint', true)
    bot.setControlState('jump', dist < 3)
    setTimeout(() => { try { bot.clearControlStates() } catch {} }, 1200)
    if (now - lastReflexLog > 8000) {
      lastReflexLog = now
      note('reflex_flee', true, { health: bot.health, target: nearest.name, armed })
    }
    return
  }

  activeBlacklist(attackBlacklist, now)
  const blacklisted = attackBlacklist.has(nearest.name)
  if (
    shouldReflexAttack({ hp: bot.health, distance: dist, armed }) &&
    !blacklisted &&
    now - lastAttackAt > 550
  ) {
    lastAttackAt = now
    try {
      if (weapon && (!bot.heldItem || bot.heldItem.name !== weapon.name)) {
        await bot.equip(weapon, 'hand')
      }
    } catch {}
    try { bot.attack(nearest) } catch {}
    if (now - lastReflexLog > 10000) {
      lastReflexLog = now
      note('reflex_fight', true, { target: nearest.name, health: bot.health, weapon: weapon ? weapon.name : '空手' })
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

function wrappedCount(value) {
  if (!value) return 0
  if (typeof value.size === 'number') return value.size
  if (Array.isArray(value)) return value.length
  return Object.keys(value).length
}

function reportMemory() {
  const m = process.memoryUsage()
  // 除了堆，还打三个“可能是它”的规模：实体、已加载区块列、背包条目。
  // 2026-11-17 21:15/21:16 连着崩两次都是进服后 ~45 秒、堆从 46M 直接到 1.79G，
  // 只有这两组数字能把“实体风暴 / 区块风暴 / 其它”分开。
  const entities = bot && bot.entities ? wrappedCount(bot.entities) : 0
  const columns = bot && bot.world
    ? (typeof bot.world.getColumns === 'function'
      ? wrappedCount(bot.world.getColumns())
      : wrappedCount(bot.world.columns))
    : 0
  const inventory = bot && bot.inventory && typeof bot.inventory.items === 'function'
    ? bot.inventory.items().length
    : 0
  console.log(
    'MEM',
    'heap=' + Math.round(m.heapUsed / 1048576) + 'M',
    'total=' + Math.round(m.heapTotal / 1048576) + 'M',
    'rss=' + Math.round(m.rss / 1048576) + 'M',
    'ents=' + entities,
    'cols=' + columns,
    'inv=' + inventory,
  )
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
// 被围住时最多往上挖几跳（一跳约 5 格）。12 跳能把 y=7 挖到 y=41，
// 留一点余量；再多就是工具/方块不够了，别一直挖下去。
const MAX_ESCAPE_HOPS = 16
// 手动挖隧道自救的边界：单块最多挖 8 秒（没镐子挖石头就是慢），一步最多 4 格。
const ESCAPE_DIG_MS = 8000
const ESCAPE_TUNNEL_STEPS = 4
// 自救要"能规划出这么远的路"才算脱困：4 格是死胡同的量级，5 格才像真的出去了。
const ESCAPE_PROBE_STEPS = 5
const ESCAPE_PROBE_MS = 800
// explore 挖不动过一次之后，这么多毫秒内不再自选 explore：线上就是这样每 30 秒
// 刷一次、70 分钟刷了 169 次，还顺手把每小时 20 次的 tick 额度烧光。
const EXPLORE_GIVEUP_COOLDOWN_MS = 5 * 60_000
let goal = null
let lastGoalStepAt = 0
let goalFailures = 0
let exploreGiveupUntil = 0
// 「原地失败」计数：连续几次移动失败但她几乎没挪窝，就说明不是路远，是出不去。
let stuckAt = null
let stuckStreak = 0

function loadGoal() {
  try { return JSON.parse(fs.readFileSync(GOAL_FILE, 'utf8')) } catch { return null }
}
function saveGoal(g) {
  try { fs.writeFileSync(GOAL_FILE, JSON.stringify(g)) } catch {}
}
// ── 计划（多步目标）────────────────────────────────────────────────────
// 计划存在 plan.json 里，跨 tick 跨重启；执行器每轮取一步转成 goal 推进。
const PLAN_FILE = path.join(LOG_DIR, 'plan.json')
let plan = null
let planStepIndex = null
let lastAutoGoalAt = 0
// 休息：连续干活久了就停一会儿，别凌晨两点还在挖矿。
let activeSince = 0
let goalsDoneSinceRest = 0
let restingUntil = 0
let lastRestAt = 0
// 最近死亡时间戳（保命判定用）：连续死两次就回家躲 3 分钟。
const deaths = []
// 走过的地方（每 5 秒记一次，只留 24 条）：换活时优先回到已验证可达的点。
const BEDTIME_START = parseHour(process.env.MC_BEDTIME_START, DEFAULT_START)
const BEDTIME_END = parseHour(process.env.MC_BEDTIME_END, DEFAULT_END)
// 作息：到点直接下线（不是游戏里睡一觉继续玩），早上到点再上。
let inBed = false
function bedtimeTick() {
  const asleep = inBedtime({ now: new Date(), startHour: BEDTIME_START, endHour: BEDTIME_END })
  if (asleep && !inBed) {
    inBed = true
    const hours = Math.round((msUntilWake({ now: new Date(), startHour: BEDTIME_START, endHour: BEDTIME_END }) / 3600_000) * 10) / 10
    note('bedtime', true, { startHour: BEDTIME_START, endHour: BEDTIME_END, wakeInHours: hours })
    setActivity('睡了')
    try {
      bot.quit('晚安，我去睡了')
    } catch {}
    return
  }
  if (!asleep && inBed) {
    inBed = false
    note('wakeup', true, {})
    connect()
  }
}

const posHistory = []
function rememberPosition() {
  if (!bot || !bot.entity) return
  const p = bot.entity.position
  const last = posHistory[posHistory.length - 1]
  if (last && Math.hypot(p.x - last.x, p.z - last.z) < 2) return
  posHistory.push({ x: p.x, y: p.y, z: p.z })
  if (posHistory.length > 24) posHistory.shift()
}
const HOME = homeFromEnv(process.env)
let shelterUntil = 0

function loadPlan() {
  try {
    plan = JSON.parse(fs.readFileSync(PLAN_FILE, 'utf8'))
    if (plan && !Array.isArray(plan.steps)) plan = null
  } catch {
    plan = null
  }
  planStepIndex = null
}

function persistPlan() {
  try {
    fs.mkdirSync(LOG_DIR, { recursive: true })
    fs.writeFileSync(PLAN_FILE, plan ? JSON.stringify(plan) : 'null')
  } catch (e) {
    console.error('PLAN_SAVE_FAIL', e && e.message ? e.message : String(e))
  }
}

/** 计划的一步 → 现有 goal 机制（gather/build/tunnel/farm/sleep/craft/goto/explore）。 */
function goalFromStep(step) {
  if (!step) return null
  const base = { kind: step.kind, note: step.note || '', done: 0 }
  if (step.kind === 'gather') return { ...base, block: step.block, count: step.count, done: 0 }
  if (step.kind === 'build') {
    return { ...base, block: step.block, x: step.x, y: step.y, z: step.z, w: step.w, d: step.d, h: step.h }
  }
  if (step.kind === 'tunnel' || step.kind === 'goto' || step.kind === 'explore') {
    return { ...base, x: step.x, y: step.y, z: step.z }
  }
  if (step.kind === 'farm') return { ...base, crop: step.crop, x: step.x, y: step.y, z: step.z, count: step.count }
  if (step.kind === 'sleep') return { kind: 'sleep', note: step.note || '', done: 0 }
  if (step.kind === 'craft') return { kind: 'craft', item: step.item, count: step.count, note: step.note || '' }
  return null
}

/**
 * 探索/前往类目标的落脚层校正。
 *
 * 目标点常常是半空或山体里：40 格外的点 y 抄她当前高度，几乎必然寻路超时
 * （实测 8 分钟里 explore 目标反复 go-near timeout）。这里统一在设置目标前把 y
 * 换成"脚下一格实心、头顶两格空"的层。
 */
function withStandableY(goal) {
  if (!goal || (goal.kind !== 'explore' && goal.kind !== 'goto')) return goal
  if (!bot || !bot.entity) return goal
  const solid = (bx, by, bz) => {
    const block = bot.blockAt(new Vec3(Math.round(bx), Math.round(by), Math.round(bz)))
    return Boolean(block) && !AIR_NAMES.has(block.name)
  }
  const y = pickStandableY({ x: goal.x, z: goal.z, fromY: bot.entity.position.y, isSolid: solid })
  if (y !== null) goal.y = y
  return goal
}

function setGoal(next) {
  goal = next
  goalFailures = 0
  // 换了新目标就重新数「原地失败」：判定针对的是"同一个目标原地卡住"。
  // 起点记成"刚下目标时的坐标"，这样第一次失败就能看出这一趟动没动过。
  stuckStreak = 0
  stuckAt = bot && bot.entity ? { ...pos() } : null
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
  // 背包满了先存一趟：不然 collectBlock 会去找箱子，找不到就整步失败。
  const room = await makeRoomForLoot()
  if (room && room.moved) note('stash', true, { moved: room.moved, chest: room.chest })
  const id = bot.registry.blocksByName[g.block]
  if (!id) throw new Error('unknown block: ' + g.block)
  let found = bot.findBlocks({ matching: id.id, maxDistance: 24, count: 4 })
  if (!found.length) {
    // 周围 24 格真的没有：换个方向走三十格再找（最多三次）。
    // 以前这里直接抛错，失败三次目标就 stalled，她只能干等主人再喊一次。
    const attempt = Number(g.roams || 0)
    if (!shouldKeepRoaming({ attempt })) {
      throw new Error('周围找过了（换过 ' + attempt + ' 个方向）还是没有 ' + g.block)
    }
    const from = bot.entity.position
    const target = roamTarget({ x: from.x, y: from.y, z: from.z, attempt })
    // 目标点的 y 不能照抄她的高度：平地上就是 20 多格悬空，GoalNear 永不可达。
    const solid = (bx, by, bz) => {
      const block = bot.blockAt(new Vec3(Math.round(bx), Math.round(by), Math.round(bz)))
      return Boolean(block) && !AIR_NAMES.has(block.name)
    }
    const standY = pickStandableY({ x: target.x, z: target.z, fromY: from.y, isSolid: solid })
    if (standY !== null) target.y = standY
    setActivity('去' + target.direction + '边找' + g.block)
    try {
      await withPathLock(async () => {
        resetMovements()
        await withTimeout(
          bot.pathfinder.goto(new goals.GoalNear(target.x, target.y, target.z, 3)),
          25000,
          'roam',
          stopPathing,
        )
      })
    } catch (e) {
      // 这个方向走不过去：记一次尝试，下一个 tick 换方向（不算目标失败）。
      g.roams = attempt + 1
      saveGoal(g)
      note('goal_roam', false, { block: g.block, direction: target.direction, error: e && e.message ? e.message : String(e) })
      return
    }
    g.roams = attempt + 1
    saveGoal(g)
    note('goal_roam', true, { block: g.block, direction: target.direction, attempt: attempt + 1 })
    found = bot.findBlocks({ matching: id.id, maxDistance: 24, count: 4 })
    if (!found.length) return // 走到了还是没有：下一个 tick 换方向
  }
  let lastError = null
  for (const pos of found) {
    const block = bot.blockAt(pos)
    if (!block) continue
    busy++
    try {
      // 不再用 mineflayer-collectblock：它内部会自己再算一次路
      // （GoalLookAtBlock），而那条路径是进服后把堆从 46M 冲到 1.79G 的
      // 主要嫌疑（2026-11-17 21:31 再加 searchRadius 之后仍连崩四次）。
      // 这里只做两件事：走到够得着的位置（goNear 自带带距离预算的寻路），挖掉。
      await goNear(block.position, 2)
      if (!bot.canDigBlock(block)) throw new Error('挖不了 ' + block.name)
      await withTimeout(bot.dig(block), 20000, 'goal-dig')
      g.done = (g.done || 0) + 1
      if (g.done >= (g.count || 16)) {
        const done = g.done
        goal = null
        goalFailures = 0
        saveGoal(null)
        setActivity('歇一会儿')
        goalsDoneSinceRest++
        if (!activeSince) activeSince = Date.now()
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

/** 空心小屋的蓝图：地板 + 四面墙，正面中间留 2 格门洞。 */
function buildPlan(block, x, y, z, w, d, h, door) {
  const cells = []
  const mid = Math.floor(d / 2)
  for (let dy = 0; dy < h; dy++) {
    for (let dx = 0; dx < w; dx++) {
      for (let dz = 0; dz < d; dz++) {
        const floor = dy === 0
        const wall = dx === 0 || dx === w - 1 || dz === 0 || dz === d - 1
        if (!floor && !wall) continue
        // 门洞开在 x 最小那一面的中间，1-2 格高
        if (door && dx === 0 && dz === mid && (dy === 1 || dy === 2)) continue
        cells.push({ x: x + dx, y: y + dy, z: z + dz })
      }
    }
  }
  return cells
}

/** 建造一步：补一块墙/地板；位置被别的方块占了就先挖掉。 */
async function stepBuild(g) {
  setActivity('建造 ' + g.block)
  const plan = buildPlan(g.block, g.x, g.y, g.z, g.w, g.d, g.h, g.door)
  let placed = 0
  let missing = null
  for (const cell of plan) {
    const block = bot.blockAt(new Vec3(cell.x, cell.y, cell.z))
    if (block && block.name === g.block) {
      placed++
      continue
    }
    if (!missing) missing = { cell, occupied: block && block.boundingBox !== 'empty' ? block.name : '' }
  }
  g.placed = placed
  g.total = plan.length
  if (!missing) {
    goal = null
    goalFailures = 0
    saveGoal(null)
    setActivity('房子盖好了')
    note('goal_done', true, { kind: 'build', block: g.block, total: plan.length })
    return
  }
  if (missing.occupied) {
    await digAt(missing.cell.x, missing.cell.y, missing.cell.z)
    saveGoal(goal)
    return
  }
  // 建造不走寻路：3×3 的小屋，站到中间就够得着所有格子；够不着就走两步。
  // （这台服务器上 pathfinder 的 goto 对 3–4 格的目标也经常 20 秒超时，
  //  但裸前进 walk 是好用的。）
  const center = new Vec3(g.x + (g.w - 1) / 2, g.y, g.z + (g.d - 1) / 2)
  if (bot.entity.position.distanceTo(center) > g.w) {
    await goNear(center, 6)
  }
  const targetVec = new Vec3(missing.cell.x, missing.cell.y, missing.cell.z)
  for (let attempt = 0; attempt < 2; attempt++) {
    if (bot.entity.position.distanceTo(targetVec) <= 4.4) break
    await bot.lookAt(targetVec.offset(0, 1, 0), true)
    bot.setControlState('forward', true)
    await new Promise((r) => setTimeout(r, 600))
    bot.setControlState('forward', false)
    await new Promise((r) => setTimeout(r, 200))
  }
  await placeAt(g.block, missing.cell.x, missing.cell.y, missing.cell.z)
  saveGoal(goal)
}

/** 挖通道：开挖掘寻路走到目标点。 */
async function stepTunnel(g) {
  setActivity('挖通道')
  await pathWithDigging(g.x, g.y, g.z)
  goal = null
  goalFailures = 0
  saveGoal(null)
  setActivity('通道挖通了')
  note('goal_done', true, { kind: 'tunnel', x: g.x, y: g.y, z: g.z })
}

/** 种地：一格一格翻土 + 下种。 */
async function stepFarm(g) {
  setActivity('种 ' + g.crop)
  const cx = Number.isFinite(g.x) ? g.x : Math.floor(bot.entity.position.x)
  const cz = Number.isFinite(g.z) ? g.z : Math.floor(bot.entity.position.z)
  const cy = Number.isFinite(g.y) ? g.y : Math.floor(bot.entity.position.y) - 1
  let done = 0
  let planted = false
  for (let dx = 0; dx < g.size; dx++) {
    for (let dz = 0; dz < g.size; dz++) {
      const soil = bot.blockAt(new Vec3(cx + dx, cy, cz + dz))
      const above = bot.blockAt(new Vec3(cx + dx, cy + 1, cz + dz))
      const already = above && /_wheat$|_carrots$|_potatoes$|_beetroots$|_melon_stem$|_pumpkin_stem$/.test(above.name)
      if (already) { done++; continue }
      if (!planted) {
        await plantCrop(g.crop, cx + dx, cy, cz + dz)
        planted = true
        done++
      }
    }
  }
  g.done = done
  g.total = g.size * g.size
  if (done >= g.total) {
    goal = null
    goalFailures = 0
    saveGoal(null)
    setActivity('种完了')
    note('goal_done', true, { kind: 'farm', crop: g.crop, total: g.total })
    return
  }
  saveGoal(goal)
}

// 单次寻路能接受的直线距离上限：searchRadius（96）的两倍。
const MAX_WALK_GAP = 192

// goalTick 由 setInterval 每 2.5 秒调一次，但它自己会 await 一个可能几十秒
// 的步骤（寻路 + 放置）。没有这道门，下一步会在上一步还没结束时开跑，两个
// goto 互相 cancel —— 线上表现就是 "The goal was changed before it could be
// completed!" 和 "go-near timeout"，一步都做不成。
let goalStepping = false

// ── 计划/目标里的「一步」──────────────────────────────────────────────
// 这几个种类只有"一整步"的动作，和 stepGather/stepBuild 那类逐次推进的
// 采集目标不同：成功就把 goal 清掉。抽成函数是为了让「执行器认识哪些种类」
// 只有一份清单（下面的 GOAL_STEPS）——启动时校验 goal.json 也读它。
// 以前那份 KNOWN_GOAL_KINDS 是另抄的四个种类，于是执行器自己写的 escape
// 目标在重启后被当成"旧版本残留"丢掉（线上 `GOAL_DROPPED 不支持的目标类型 escape`）。

/** 睡觉：和 mc_bot_sleep 动作走同一份实现（找任意 *_bed、没床就从背包放）。 */
async function stepSleepGoal() {
  await sleepInBed()
  goal = null
  saveGoal(null)
  note('goal_done', true, { kind: 'sleep' })
}

async function stepCraftGoal(g) {
  // item 要在清 goal 之前取：先 `goal = null` 再读 `goal.item` 会抛
  // "Cannot read properties of null (reading 'item')"，把一次成功的合成记成失败。
  const item = g.item
  await doAction({ action: 'craft', args: { item, count: g.count } })
  goal = null
  saveGoal(null)
  note('goal_done', true, { kind: 'craft', item })
}

async function stepGotoGoal(g) {
  const kind = g.kind
  const from = pos()
  const far = from ? Math.hypot(g.x - from.x, g.z - from.z) : 0
  await goNear({ x: g.x, y: g.y, z: g.z }, 3)
  // "走过去了"要看位移，不能只看 goNear 返回：2026-11-17 21:48 线上连着几条
  // explore 目标 1 秒内 goal_done，但她一格没动（卡在坑里，寻路直接 noPath，
  // 而 goNear 在"已经在范围内"时会早退）。假完成会绕过失败计数，自救永远不触发。
  const after = pos()
  const moved = from && after ? Math.hypot(after.x - from.x, after.z - from.z) : 0
  if (far > 3 && moved < 1) {
    throw new Error('原地没动（目标 ' + g.x + ',' + g.y + ',' + g.z + '，还差 ' + Math.round(far) + ' 格）')
  }
  goal = null
  saveGoal(null)
  note('goal_done', true, { kind })
}

/**
 * 被围住时的自救：一跳 5 格往上挖。不一次挖到地表——实测直接 tunnel 到
 * 40 格高的地表连试两次都是 `tunnel timeout after 88000ms`，而 5 格一跳
 * 一跳一个准（12 跳从 y=7 挖到 y=41）。
 *
 * 返回 true 表示"这一轮到此为止"（放弃 / 这一跳失败 / 已经爬出来）：
 * 这些分支以前是直接 `return`，跳过 goalTick 里 catch 之后的通用自救，
 * 否则会把 done 清零、原地重来。
 */
/**
 * 手动挖一条两格高的隧道自救（不走 pathfinder）。
 *
 * 每步：挑一个"正前方要挖的方块最少"的方向 → 挖掉脚/头两格 → 朝那边走一小步，
 * 直到 `sealedInside()` 为假、走出 maxSteps、或遇到挖不动/岩浆水。整段有时限，
 * 不会再出现"一跳 88 秒"。
 */
async function digOutTunnel({
  maxSteps = ESCAPE_TUNNEL_STEPS,
  perBlockMs = ESCAPE_DIG_MS,
  escaped = () => !sealedInside(),
  dir: wantedDir = null,
} = {}) {
  const solidAt = (dx, dz, up) => {
    const at = bot.entity.position
    const block = bot.blockAt(new Vec3(Math.floor(at.x) + dx, Math.floor(at.y) + up, Math.floor(at.z) + dz))
    return Boolean(block) && block.boundingBox === 'block'
  }
  // 方向在整个 attempt 里只挑一次。以前每步都重新挑，于是刚挖开的那一侧
  // "要挖的方块数"变成 0、反而成了最省的一面，她下一步就掉头往回走——
  // 线上表现为 x 在 -5.7 / -4.3 之间来回跳、16 跳全废（2026-11-17 13:54）。
  // 方向可以由调用方固定：跨"跳"重挑方向时，身后刚挖空的那面最省，
  // 她下一跳就掉头走回去——线上表现为 x 在 -14 和 -24 之间来回。
  let dir = wantedDir || null
  for (let step = 0; step < maxSteps; step++) {
    if (escaped()) return { out: true, steps: step, dir }
    if (!dir) {
      dir = pickTunnelDirection({ solidCount: (dx, dz) => Number(solidAt(dx, dz, 0)) + Number(solidAt(dx, dz, 1)) })
      if (!dir) return { out: false, reason: '没有可挖的方向', dir: null }
    }
    // 先头后脚：先开上面一格，免得挖脚时头顶那块掉下来/挡视线。
    for (const up of [1, 0]) {
      const at = bot.entity.position
      const block = bot.blockAt(new Vec3(Math.floor(at.x) + dir.dx, Math.floor(at.y) + up, Math.floor(at.z) + dir.dz))
      if (!block || block.boundingBox !== 'block') continue
      if (/lava|water/.test(block.name)) return { out: false, reason: '前方是 ' + block.name }
      // 挖不动就别硬挖（没带镐子挖石头会很慢）：交给下一次换方向或放弃。
      try {
        await withTimeout(bot.dig(block), perBlockMs, 'escape-dig')
      } catch (e) {
        return { out: false, reason: '挖不动 ' + block.name }
      }
    }
    const at = bot.entity.position
    try {
      await withTimeout(bot.lookAt(new Vec3(at.x + dir.dx, at.y + 1, at.z + dir.dz)), 3000, 'escape-look')
    } catch {}
    bot.setControlState('forward', true)
    await new Promise((r) => setTimeout(r, 700))
    bot.setControlState('forward', false)
  }
  return { out: escaped(), steps: maxSteps, dir }
}

// 上一轮自救挖到第几跳：脑子中途下一个新目标会把 escape 换掉，这里记着，
// 新开的 escape 在同一地点接着数，否则 16 跳的上限永远够不着。
let escapeProgress = null

/** 她手里有没有镐子（石头挖不挖得动）。 */
function pickaxeInHand() {
  const item = bot.inventory.items().find((i) => /_pickaxe$/.test(i.name.replace(/^minecraft:/, '')))
  return item ? item.name : null
}

/** 真的能走远了吗：朝四个方向各探一条路，有一条能规划出 ESCAPE_PROBE_STEPS 格才算。 */
function canWalkAway(minSteps = ESCAPE_PROBE_STEPS) {
  if (!bot || !bot.entity) return false
  for (const target of escapeProbeTargets(bot.entity.position, minSteps)) {
    const goalNear = new goals.GoalNear(target.x, target.y, target.z, 1)
    let result = null
    try {
      result = bot.pathfinder.getPathTo(defaultMovements(), goalNear, ESCAPE_PROBE_MS)
    } catch {
      result = null
    }
    if (pathGetsOut(result, minSteps)) return true
  }
  return false
}

/**
 * 自救前先把镐子弄到手：没有镐子就凿石头，一跳 8 秒还挖不动，永远出不去。
 * 只用手边有的东西（原木 → 木板 → 木棍 → 木镐），不认识的配方就抛错让上层记下。
 */
async function ensurePickaxeForEscape() {
  const has = pickaxeInHand()
  if (has) return has
  const log = bot.inventory.items().find((i) => /_log$/.test(i.name.replace(/^minecraft:/, '')))
  if (!log) throw new Error('没有镐子，背包里也没有原木可以合木镐')
  const planks = log.name.replace(/^minecraft:/, '').replace(/_log$/, '_planks')
  const free = typeof bot.inventory.emptySlotCount === 'function' ? bot.inventory.emptySlotCount() : 0
  if (free < 1) await makeRoomForLoot()
  // 工作台得先有：3×3 的镐子没它合不了，而死过一次之后她身上通常一张都没有。
  // 工作台自己是 2×2（4 块木板），不需要工作台——这一步以前漏了，于是镐子
  // 永远停在「合成不了：需要工作台」。
  if (!findNear('crafting_table', 16) && !inventoryItem('crafting_table')) {
    if (inventoryCount(planks) < 4) await craftItem(planks, 4)
    await craftItem('crafting_table', 1)
    note('escape_table', true, { planks })
  }
  // 木板可能被别的活（比如脑子刚下的"做把木剑"）吃掉，合镐子前再补一次。
  let lastError = null
  for (let attempt = 0; attempt < 2; attempt++) {
    if (inventoryCount(planks) < 3) await craftItem(planks, 3)
    if (inventoryCount('stick') < 2) await craftItem('stick', 2)
    if (inventoryCount(planks) < 3) throw new Error('木板不够做镐子（还差 ' + (3 - inventoryCount(planks)) + ' 块）')
    try {
      await craftItem('wooden_pickaxe', 1)
      lastError = null
    } catch (e) {
      lastError = e
    }
    const pick = pickaxeInHand()
    if (pick) return pick
    if (!lastError) lastError = new Error('craftItem 说做完了，背包里却没有镐子')
  }
  throw new Error('木镐合不出来：' + (lastError && lastError.message ? lastError.message : '未知原因'))
}

async function stepEscapeGoal(g) {
  // 自救的完成判据只有一个：**能规划出一条真的走得出去的路**（≥5 格）。
  //
  // 以前分两种：不 stuck 时看 `!sealedInside()`（四面里有一面不再是实心），
  // stuck 时看"水平挪了 2 格"。两种都会把 1 格凹龛当成出口——2026-11-19 她卡在
  // 一个 3 格大的石头口袋里，两头都报过 escape_out，可 4 格外的路照样 noPath，
  // 于是出去→卡住→再自救，整天在同一个洞里空转。
  const start = pos()
  const escaped = () => !sealedInside() && canWalkAway()
  if (!sealedInside() && canWalkAway()) {
    const hops = Number(g.done || 0)
    escapeProgress = null
    goal = null
    saveGoal(null)
    setActivity('出来了')
    note('escape_out', true, { hops, at: pos(), reason: 'can_walk' })
    return true
  }
  // 接着上一轮挖：脑子中途换目标会把 escape 顶掉，跳数不能跟着归零。
  const carried = resumeEscapeHops(escapeProgress, start, Date.now())
  if (carried > Number(g.done || 0)) {
    g.done = carried
    saveGoal(g)
  }
  if (Number(g.done || 0) >= MAX_ESCAPE_HOPS) {
    const hops = Number(g.done || 0)
    escapeProgress = { x: start.x, z: start.z, done: hops, at: Date.now() }
    goal = null
    saveGoal(null)
    setActivity('挖了半天还在石头里，先歇会儿')
    note('escape_giveup', true, { hops })
    return true
  }
  // 先置办工具：没有镐子就凿石头，一跳 8 秒还挖不动，永远出不去。
  if (!g.toolTried) {
    g.toolTried = true
    try {
      const pick = await ensurePickaxeForEscape()
      if (pick) note('escape_tool', true, { pickaxe: pick })
    } catch (e) {
      const message = e && e.message ? e.message : String(e)
      note('escape_no_pickaxe', false, { error: message })
    }
    saveGoal(g)
  }
  const before = start
  // 同一地点接着上一跳的方向挖：不固定的话，每跳都会挑"身后刚挖空的那面"，
  // 于是她在 -14 和 -24 之间来回走，16 跳全废。
  const resumeDir = escapeProgress && escapeProgress.dir ? escapeProgress.dir : null
  const result = await digOutTunnel({ escaped, dir: resumeDir })
  if (result.out) {
    const hops = Number(g.done || 0) + 1
    escapeProgress = null
    goal = null
    saveGoal(null)
    setActivity('爬出来了')
    note('escape_out', true, { hops, at: pos(), steps: result.steps, stuck: g.stuck === true })
    return true
  }
  // 这一跳没挖通不算目标失败：下一跳换个方向接着挖，别把自救也记成做不动。
  g.done = Number(g.done || 0) + 1
  escapeProgress = { x: start.x, z: start.z, done: Number(g.done), dir: result.dir || resumeDir, at: Date.now() }
  saveGoal(g)
  note('escape_hop', false, { hop: g.done, from: before, error: result.reason || '挖了几格还是没出去' })
  return true
}

/**
 * 执行器认识的 goal 种类 —— **唯一清单**。
 * 启动时校验持久化的 goal.json、goalTick 取分支，都读这一份；加一个种类
 * 就必须在这里挂上实现，否则 Map 构造时就会因为函数未定义而启动失败。
 */
const GOAL_STEPS = new Map([
  ['gather', stepGather],
  ['build', stepBuild],
  ['tunnel', stepTunnel],
  ['farm', stepFarm],
  ['sleep', stepSleepGoal],
  ['craft', stepCraftGoal],
  ['explore', stepGotoGoal],
  ['goto', stepGotoGoal],
  ['escape', stepEscapeGoal],
])

async function goalTick() {
  if (goalStepping) return
  // ── 休息 ──
  if (restingUntil && Date.now() < restingUntil) {
    if (goal) {
      goal = null
      saveGoal(null)
    }
    return
  }
  if (restingUntil && Date.now() >= restingUntil) {
    restingUntil = 0
    lastRestAt = Date.now()
    activeSince = Date.now()
    goalsDoneSinceRest = 0
    note('rest_over', true, {})
  }
  if (shouldRest({ activeSince, goalsDone: goalsDoneSinceRest, lastRestAt, now: Date.now() })) {
    const action = restAction({ timeOfDay: bot && bot.time ? bot.time.timeOfDay : 0, hasBed: nearbyFacilities().includes('bed') })
    restingUntil = restUntil(Date.now())
    activeSince = 0
    note('rest', true, { kind: action.kind, until: new Date(restingUntil).toISOString() })
    setActivity(action.note)
    if (action.kind === 'sleep' && !goal) {
      const bed = bot.findBlock({ matching: bedBlockIds(), maxDistance: 16 })
      if (bed) setGoal({ kind: 'sleep', note: action.note, done: 0, owner: false })
    }
    return
  }
  // ── 计划推进 ──
  if (plan && planStepIndex !== null && !goal) {
    // 上一步的 goal 已经清掉 = 做完了
    markDone(plan, planStepIndex)
    planStepIndex = null
    persistPlan()
    note('plan_step_done', true, { plan: describePlan(plan) })
  }
  if (plan && planFinished(plan)) {
    note('plan_done', true, { plan: describePlan(plan) })
    plan = null
    persistPlan()
  }
  if (!goal && plan) {
    const next = nextStep(plan)
    if (next) {
      planStepIndex = next.index
      setGoal(withStandableY(goalFromStep(next.step)))
      setActivity('按计划：' + (next.step.note || next.step.kind))
      return
    }
  }
  // ── 自选目标：没目标、没计划，就自己挑活干（30 秒最多一次）──
  // 保命优先：刚连着死了两次，就别再自己派活了，先回家
  if (!goal && !plan && status.connected && bot && bot.entity) {
    const streak = deathStreak({ deaths, now: Date.now() })
    if (streak.shelter && Date.now() < streak.until) {
      if (!shelterUntil) {
        shelterUntil = streak.until
        note('shelter', true, { deaths: streak.deaths, until: new Date(streak.until).toISOString() })
      }
      const walkHome = shelterGoal({ position: bot.entity.position, home: HOME })
      if (walkHome) {
        setGoal(walkHome)
        return
      }
    } else if (shelterUntil && Date.now() >= shelterUntil) {
      shelterUntil = 0
      note('shelter_over', true, {})
    }
  }
  if (!goal && !plan && Date.now() - lastAutoGoalAt > 30000 && status.connected && bot && bot.entity) {
    lastAutoGoalAt = Date.now()
    // 先看她是不是被石头封住了：这种状态下自选 explore 一定 noPath，
    // 挑一百次也出不去，只会 30 秒刷一次（线上 169 次）。直接改成往上挖。
    if (sealedInside()) {
      if (!activeSince) activeSince = Date.now()
      setGoal({ kind: 'escape', note: '被石头围住了，自己挖出去', done: 0 })
      note('auto_goal', true, { kind: 'escape', note: '被石头围住了，自己挖出去' })
      setActivity('被石头围住了，自己挖出去')
      return
    }
    const choice = chooseIdleGoal({ state: summary(), seed: Math.floor(Date.now() / 1000) })
    const autoGoal = goalFromIdleChoice(choice, bot.entity.position)
    if (autoGoal) {
      // explore/goto 刚失败过就冷却一会儿：同一条走不动的路，再挑十次也一样。
      const roaming = autoGoal.kind === 'explore' || autoGoal.kind === 'goto'
      if (roaming && Date.now() < exploreGiveupUntil) {
        note('auto_goal_cooled', true, { kind: autoGoal.kind })
        return
      }
      if (!activeSince) activeSince = Date.now()
      setGoal(withStandableY(autoGoal))
      note('auto_goal', true, { kind: autoGoal.kind, note: autoGoal.note || '' })
      setActivity(autoGoal.note || ('自己找活干：' + autoGoal.kind))
      return
    }
  }
  if (!goal || goal.stalled) return
  if (!bot || !bot.entity || !status.connected || busy > 0 || eating) return
  // 睡着的时候放不了方块（服务端直接拒），失败三次就会把目标标成 stalled。
  // 这不是"做不动"，是她该睡了：跳过这一步，等她醒来/被叫醒再继续。
  if (bot.isSleeping) return
  const now = Date.now()
  if (now - lastGoalStepAt < GOAL_STEP_MS) return
  lastGoalStepAt = now
  goalStepping = true
  try {
    const step = GOAL_STEPS.get(goal.kind)
    if (!step) throw new Error('不认识的目标类型: ' + goal.kind)
    if ((await step(goal)) === true) return
  } catch (e) {
    // 睡着时做不了任何动作（服务端会拒绝），这不是"做不动"。
    // 她刚躺下、这一步在检查和放置之间跨过了入眠，也不该记一次失败。
    if (bot && bot.isSleeping) return
    goalFailures++
    const message = e && e.message ? e.message : String(e)
    // 失败必须进卡（需求 §九.5）：下一张卡里要看得见「同一件事失败了几次」。
    // 动作名要带上真正的 kind——以前一律写 goal_gather，build 失败也会被记成
    // 「采集」，排查时根本看不出是哪一种目标在失败。
    note('goal_' + (goal ? goal.kind : 'goal'), false, {
      block: goal ? (goal.block || goal.crop || '') : '',
      kind: goal ? goal.kind : '',
      error: message,
      failures: goalFailures,
    })
    console.error('GOAL_STEP_ERROR', goal ? goal.kind : '?', message, e && e.stack ? e.stack.split('\n')[1] : '')
    // escape 自己的失败在它的分支里已经处理过（哪一跳没挖通就换下一跳），
    // 这里再走一遍通用自救只会把 done 清零、原地重来。
    if (goal && goal.kind === 'escape') {
      note('escape_hop', false, { error: message })
      return
    }
    // 「原地失败」：连续几次失败而坐标几乎没动，比"四面都是墙"更该认账——
    // 她可能只有一侧有一格空气，几何判据看不出来，但一样一步都走不了。
    const here = pos()
    const moved = stuckAt ? Math.hypot(here.x - stuckAt.x, here.y - stuckAt.y, here.z - stuckAt.z) : 0
    stuckStreak = moved < 1 ? stuckStreak + 1 : 1
    stuckAt = here
    // 分类失败原因，按类自救：找不到就换方向、够不着就换目标、环境不满足就换活。
    // 「出不去」和「路太远」错误串一模一样（都是 No path to the goal!），只能看现场。
    const noMove = moved < 1.5
    const cause = escalateToDigOut({ stuckFailures: stuckStreak, boxed: sealedInside() })
      ? ENCLOSED
      : classifyFailure(message)
    // explore 自己失败就收手：不然 switch → explore → timeout → switch 会无限刷
    // （22 分钟里 56 次自救、50 次都是 explore 超时）
    // 但如果她这一趟一格都没挪动，那就不是"逛累了"，是出不去：直接改成挖出去。
    if (goal && goal.kind === 'explore' && (cause === 'timeout' || cause === 'unreachable')) {
      if (noMove) {
        goal = {
          kind: 'escape',
          note: '原地一步没动，自己挖出去',
          done: resumeEscapeHops(escapeProgress, pos(), Date.now()),
          stuck: true,
        }
        goalFailures = 0
        saveGoal(goal)
        setActivity('一步都走不动，自己挖出去')
        note('escape_start', true, { cause, moved: Math.round(moved * 10) / 10 })
        return
      }
      goal = null
      goalFailures = 0
      saveGoal(null)
      setActivity('逛累了，歇会儿')
      // 再挂一段冷却：否则空闲自选目标 30 秒后又挑一个 explore，还是同一条走不动
      // 的路，只能把 tick 额度烧光（线上 169 次就是这么来的）。
      exploreGiveupUntil = Date.now() + EXPLORE_GIVEUP_COOLDOWN_MS
      note('explore_giveup', true, { cause, cooldownMs: EXPLORE_GIVEUP_COOLDOWN_MS })
      return
    }
    const verdict = recoveryFor({
      cause,
      failures: goalFailures,
      roams: goal ? Number(goal.roams || 0) : 0,
    })
    note('goal_recover', true, { cause, action: verdict.action, reason: verdict.reason })
    if (verdict.action === 'dig_out') {
      // 被石头围住：改成一个"往上挖"的目标，由 step 一跳一跳执行。
      goal = {
        kind: 'escape',
        note: '被石头围住了，自己挖出去',
        done: resumeEscapeHops(escapeProgress, pos(), Date.now()),
        stuck: true,
      }
      goalFailures = 0
      saveGoal(goal)
      setActivity('被石头围住了，自己挖出去')
      note('escape_start', true, { at: pos() })
      return
    }
    if (verdict.action === 'switch' && goal) {
      // 冷却期内别再换个"同样走不动"的探索目标：换活换的还是 goNear，路没变就还是
      // noPath。线上就是这样每 30 秒换一次、换了 169 次还在原地。
      if (Date.now() < exploreGiveupUntil) {
        goal = null
        goalFailures = 0
        saveGoal(null)
        setActivity('换了几次都不动，先歇会儿')
        note('switch_cooled', true, { cause })
        return
      }
      // 换活：给一个几乎不会失败的探索目标，避免 stalled 之后干等
      const alt = withStandableY(
        switchTo({
          position: bot.entity.position,
          history: posHistory,
          seed: Math.floor(Date.now() / 1000),
        }),
      )
      goal = alt
      goalFailures = 0
      saveGoal(goal)
      setActivity(alt.note || '换点别的活')
      exploreGiveupUntil = Date.now() + EXPLORE_GIVEUP_COOLDOWN_MS
      if (plan) {
        // 计划里的这步做不动：标记失败，下一轮取下一步/重规划
        if (planStepIndex !== null) markFailed(plan, planStepIndex)
        planStepIndex = null
        persistPlan()
      }
      return
    }
    if (goalFailures >= 3 && goal) {
      // 连续三次做不动就停下，不自己绕路、不自己换目标：把失败写进卡里，
      // 让那颗脑子决定换做法还是先放下（需求 §五.4 / §九.5）。
      goal.stalled = true
      goal.failures = goalFailures
      saveGoal(goal)
      if (plan && planStepIndex !== null) {
        const verdict = markFailed(plan, planStepIndex)
        persistPlan()
        note('plan_step_failed', false, { plan: describePlan(plan), retry: verdict.retry, replan: verdict.replan })
        if (verdict.replan) {
          // 这步放弃了：清掉当前目标，让下一轮去取下一步（或重新规划）
          planStepIndex = null
          goal = null
          saveGoal(null)
        }
      }
      setActivity('目标做不动了')
      note('goal_failed', false, { block: goal.block, failures: goalFailures })
    }
  } finally {
    goalStepping = false
  }
  if (brain) brain.noteGoalFailures(goalFailures)
}

function startGoalRunner() {
  goal = loadGoal()
  // 校验读的必须是执行器真正实现的那份清单（GOAL_STEPS），不能另抄一份：
  // 2026-11-17 那份手抄的四种（gather/build/tunnel/farm）漏了 escape，
  // 而 escape 正是执行器自己在"被石头围住"时写进 goal.json 的，于是每次重启
  // 都把它当旧版本残留丢掉（`GOAL_DROPPED 不支持的目标类型 escape`）。
  if (goal && !GOAL_STEPS.has(goal.kind)) {
    // 旧版本的规则自主会在 goal.json 里留下 instinct 目标。现在只有那颗脑子
    // 能下目标，这种残留直接丢掉：留着会让执行器每 2.5 秒失败一次，
    // 还会在重连后立刻触发一次没用的 tick。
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
    bedtimeTick()
  }, 60_000)
  setInterval(() => {
    if (inBed) return
    rememberPosition()
    goalTick().catch((e) => console.error('GOAL_ERROR', e && e.message ? e.message : e))
  }, 1000)
}

loadPlan()
startReflexes()
// 内存读数（每分钟一行，只在 journal 里）：2026-11-17 09:41–10:34 崩了 47 次，
// 每次进服约 45 秒就把 1.8G 堆吃满，之后又自己好了——日志里什么线索都没有。
// 有这条曲线，下次再涨就能对上"崩之前她在干什么"。
// 用 unref：这个定时器不该拖住任何退出路径。
setInterval(reportMemory, 60_000).unref()
reportMemory()

// ── 堆守卫 ──────────────────────────────────────────────────────────────
// 光给 searchRadius 设上限还不够：2026-11-17 21:31 又在挖矿目标上连崩四次
// （挖矿的 A* 是三维搜索，96² 再乘纵向就很大）。A* 每 tick 只算 40ms 就让出
// 事件循环，所以 1 秒级的检查能抢在 V8 中止之前把寻路/采集停掉，换来的是
// "这一步失败"而不是"整个进程 1.8G 崩掉"。
const HEAP_GUARD_BYTES = 700 * 1024 * 1024
let heapGuardAt = 0
setInterval(() => {
  const used = process.memoryUsage().heapUsed
  if (used <= HEAP_GUARD_BYTES) return
  if (Date.now() - heapGuardAt < 5000) return
  heapGuardAt = Date.now()
  console.error(
    'HEAP_GUARD',
    'heap=' + Math.round(used / 1048576) + 'M',
    'goal=' + (goal ? goal.kind : 'none'),
    'at=' + JSON.stringify(pos()),
  )
  try { stopPathing() } catch {}
}, 1000).unref()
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
