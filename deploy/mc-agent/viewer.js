// 真实材质画面：prismarine-viewer 在本地起一个 three.js 页面，headless Chromium 截图。
//
// 为什么放在一个可选模块里：这套东西要装 prismarine-viewer + puppeteer（含约
// 170MB 的 Chromium）。装不上、起不来、显存不够都不应该影响她走路/挖方块——
// 所以这里的每个入口都可以失败，调用方拿到 null 就退回自带的体素光线投射。
import http from 'node:http'
import { inflateSync } from 'node:zlib'
import { setTimeout as delay } from 'node:timers/promises'

const DEFAULT_PORT = Number(process.env.VIEWER_PORT || 3007)
const VIEW_W = Number(process.env.VIEWER_WIDTH || 960)
const VIEW_H = Number(process.env.VIEWER_HEIGHT || 540)

let viewer = null // prismarine-viewer 实例（bot 解绑前一直存在）
let browser = null // puppeteer 浏览器
let starting = null // 正在启动的 promise（并发去重）
let lastError = null
let lastShotAt = 0

/**
 * 解出 PNG 的像素（只支持 8 位 RGB/RGBA，够读 Chromium 的截图）。
 *
 * 用来判断"世界画出来了没有"：区块是逐步推过来的，页面刚打开时只有天空，
 * 这时候截图会得到一张空图。实测第一次就栽在这上面——截到 960×540 的纯天空。
 */
export function decodePng(png) {
  let offset = 8
  let width = 0
  let height = 0
  let channels = 3
  const idat = []
  while (offset + 8 <= png.length) {
    const length = png.readUInt32BE(offset)
    const type = png.subarray(offset + 4, offset + 8).toString('ascii')
    const data = png.subarray(offset + 8, offset + 8 + length)
    if (type === 'IHDR') {
      width = data.readUInt32BE(0)
      height = data.readUInt32BE(4)
      if (data[8] !== 8) throw new Error('只支持 8 位 PNG')
      if (data[9] === 2) channels = 3
      else if (data[9] === 6) channels = 4
      else throw new Error('只支持 RGB/RGBA PNG')
      if (data[12] !== 0) throw new Error('不支持交错 PNG')
    } else if (type === 'IDAT') {
      idat.push(data)
    } else if (type === 'IEND') {
      break
    }
    offset += 12 + length
  }
  const raw = inflateSync(Buffer.concat(idat))
  const stride = width * channels
  const out = Buffer.alloc(stride * height)
  const paeth = (a, b, c) => {
    const p = a + b - c
    const pa = Math.abs(p - a)
    const pb = Math.abs(p - b)
    const pc = Math.abs(p - c)
    return pa <= pb && pa <= pc ? a : pb <= pc ? b : c
  }
  for (let y = 0; y < height; y++) {
    const filter = raw[y * (stride + 1)]
    const line = raw.subarray(y * (stride + 1) + 1, y * (stride + 1) + 1 + stride)
    const prev = y > 0 ? out.subarray((y - 1) * stride, y * stride) : null
    const cur = out.subarray(y * stride, (y + 1) * stride)
    for (let i = 0; i < stride; i++) {
      const a = i >= channels ? cur[i - channels] : 0
      const b = prev ? prev[i] : 0
      const c = prev && i >= channels ? prev[i - channels] : 0
      let value = line[i]
      if (filter === 1) value += a
      else if (filter === 2) value += b
      else if (filter === 3) value += (a + b) >> 1
      else if (filter === 4) value += paeth(a, b, c)
      cur[i] = value & 0xff
    }
  }
  return { width, height, channels, data: out }
}

/** 非天空像素占比：天空是浅蓝（蓝明显大于红），地面/方块不是。 */
export function nonSkyRatio(png) {
  const { width, height, channels, data } = decodePng(png)
  let sky = 0
  let total = 0
  for (let i = 0; i < width * height; i++) {
    const r = data[i * channels]
    const g = data[i * channels + 1]
    const b = data[i * channels + 2]
    total++
    if (b > r + 18 && b > 150 && g > 150) sky++
  }
  return total === 0 ? 0 : 1 - sky / total
}

function ping(port, timeoutMs = 1000) {
  return new Promise((resolve) => {
    const req = http.get({ host: '127.0.0.1', port, path: '/', timeout: timeoutMs }, (res) => {
      res.resume()
      resolve(res.statusCode === 200 || res.statusCode === 304)
    })
    req.on('timeout', () => {
      req.destroy()
      resolve(false)
    })
    req.on('error', () => resolve(false))
  })
}

/** 起 viewer（幂等）。失败抛错，由调用方决定是否退回光线投射。 */
export async function ensureViewer(bot, port = DEFAULT_PORT) {
  if (starting) return starting
  starting = (async () => {
    if (viewer && (await ping(port))) return viewer
    const mod = await import('prismarine-viewer')
    const mount = mod.mineflayer || mod.default?.mineflayer
    if (typeof mount !== 'function') throw new Error('prismarine-viewer 没有导出 mineflayer 视图')
    // 上一次进程的 viewer 可能还没释放端口（重启时常见）：等一会儿再挂
    for (let attempt = 0; attempt < 3 && (await ping(port)); attempt++) await delay(800)
    viewer = mount(bot, {
      port,
      // 第一人称：相机跟着她的眼睛走，这才是「她看到的画面」
      firstPerson: true,
      // 视距别太大：软件渲染里每多一圈区块都更慢
      viewDistance: 5,
    })
    // 等 HTTP 起来（页面本身还要等 socket 把区块推过来）
    for (let i = 0; i < 40; i++) {
      if (await ping(port)) return viewer
      await delay(250)
    }
    throw new Error('viewer 端口没起来：' + port)
  })()
  try {
    return await starting
  } catch (error) {
    lastError = error && error.message ? error.message : String(error)
    viewer = null
    throw error
  } finally {
    starting = null
  }
}

async function ensureBrowser() {
  if (browser && browser.connected) return browser
  const puppeteer = (await import('puppeteer')).default
  browser = await puppeteer.launch({
    headless: true,
    // 这台机器到 storage.googleapis.com 只有十几 KB/s，Chromium 是本地传上去的，
    // 所以显式给路径，别让 puppeteer 去猜缓存布局。
    executablePath: process.env.CHROME_PATH || undefined,
    args: [
      '--no-sandbox',
      '--disable-setuid-sandbox',
      '--disable-dev-shm-usage',
      // 这台机器没有 GPU：让 Chromium 用 SwiftShader 软件 WebGL
      '--use-gl=swiftshader',
      '--enable-unsafe-swiftshader',
      '--disable-gpu-sandbox',
      '--hide-scrollbars',
    ],
  })
  return browser
}

/**
 * 截一张真实材质的画面。成功返回 {png, width, height, engine:'viewer'}，
 * 失败抛错（调用方退回光线投射）。
 */
export async function viewerScreenshot(bot, port = DEFAULT_PORT) {
  await ensureViewer(bot, port)
  const page = await (await ensureBrowser()).newPage()
  try {
    await page.setViewport({ width: VIEW_W, height: VIEW_H })
    await page.goto(`http://127.0.0.1:${port}/`, { waitUntil: 'domcontentloaded', timeout: 30000 })
    // canvas 出现只说明页面在跑；还要等区块/材质到齐，否则截到的是空天空
    await page.waitForFunction(() => !!document.querySelector('canvas'), { timeout: 20000 })
    // 世界是分块推过来的：轮询到画面里真的有了地面/方块再截，别把一张纯天空交出去。
    let png = null
    let best = null
    for (let attempt = 0; attempt < 12; attempt++) {
      await delay(attempt === 0 ? 1500 : 1000)
      // puppeteer v23 返回 Uint8Array，不是 Buffer；后面按 Buffer 解析 PNG
      const shot = Buffer.from(await page.screenshot({ type: 'png' }))
      const ratio = nonSkyRatio(shot)
      console.error('VIEWER_RATIO', attempt, ratio.toFixed(3))
      if (!best || ratio > best.ratio) best = { shot, ratio }
      if (ratio >= 0.25) {
        png = shot
        break
      }
    }
    if (!png) {
      // 世界一直没画出来：宁可退回光线投射，也别发一张空天空。
      throw new Error('viewer 画面里没有世界（非天空像素 ' + best.ratio.toFixed(2) + '）')
    }
    lastShotAt = Date.now()
    lastError = null
    return { png, width: VIEW_W, height: VIEW_H, engine: 'viewer' }
  } finally {
    await page.close().catch(() => {})
  }
}

/** 诊断用：不启动任何东西，只报现状。 */
export function viewerStatus() {
  return {
    installed: viewerInstalled(),
    running: viewer !== null,
    browser_connected: Boolean(browser && browser.connected),
    last_error: lastError,
    last_shot_at: lastShotAt ? new Date(lastShotAt).toISOString() : null,
    port: DEFAULT_PORT,
    view: { width: VIEW_W, height: VIEW_H },
  }
}

function viewerInstalled() {
  try {
    return Boolean(import.meta.resolve('prismarine-viewer'))
  } catch {
    return false
  }
}

/** 断开时收摊：viewer 跟着 bot 走，浏览器留着也没意义。 */
export async function closeViewer() {
  viewer = null
  if (browser) {
    const closing = browser
    browser = null
    await closing.close().catch(() => {})
  }
}
