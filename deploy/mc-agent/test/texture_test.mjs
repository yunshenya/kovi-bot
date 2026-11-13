// 贴图取样：UV 映射、最近邻采样、透明像素兜底。
//
// 跑法：node deploy/mc-agent/test/texture_test.mjs
import { deflateSync } from 'node:zlib'
import { blockTint, createTextureStore, faceUv, sampleTexture } from '../textures.js'

let failed = 0
function check(name, ok, detail) {
  if (ok) console.log(`  ok   ${name}`)
  else {
    failed++
    console.log(`  FAIL ${name}${detail ? ' :: ' + detail : ''}`)
  }
}

function crc32(buf) {
  let c = ~0
  for (const byte of buf) {
    c ^= byte
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1
  }
  return (~c) >>> 0
}
function chunk(type, data) {
  const length = Buffer.alloc(4)
  length.writeUInt32BE(data.length)
  const tag = Buffer.from(type, 'ascii')
  const crc = Buffer.alloc(4)
  crc.writeUInt32BE(crc32(Buffer.concat([tag, data])))
  return Buffer.concat([length, tag, data, crc])
}
/** 造一张 RGBA PNG：`pixel(x, y)` 返回 [r,g,b,a]。 */
function makePng(width, height, pixel, channels = 4) {
  const stride = width * channels
  const raw = Buffer.alloc((stride + 1) * height)
  for (let y = 0; y < height; y++) {
    raw[y * (stride + 1)] = 0
    for (let x = 0; x < width; x++) {
      const [r, g, b, a] = pixel(x, y)
      const base = y * (stride + 1) + 1 + x * channels
      raw[base] = r
      raw[base + 1] = g
      raw[base + 2] = b
      if (channels === 4) raw[base + 3] = a
    }
  }
  const ihdr = Buffer.alloc(13)
  ihdr.writeUInt32BE(width, 0)
  ihdr.writeUInt32BE(height, 4)
  ihdr[8] = 8
  ihdr[9] = channels === 4 ? 6 : 2
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk('IHDR', ihdr),
    chunk('IDAT', deflateSync(raw)),
    chunk('IEND', Buffer.alloc(0)),
  ])
}
const dataUri = (png) => 'data:image/png;base64,' + png.toString('base64')

// ── UV 映射 ─────────────────────────────────────────────────────────────
// 顶面：x→u、z→v
check('顶面 UV', faceUv([1.25, 2, 3.75], [1, 2, 3], [0, 1, 0]).join(',') === '0.25,0.75')
// 底面：x→u、z 翻转
check('底面 UV', faceUv([1.25, 2, 3.75], [1, 2, 3], [0, -1, 0]).join(',') === '0.25,0.25')
// 侧面：z→u、y 翻转（v 从方块顶往下）
check('+x 面 UV', faceUv([1, 2.25, 3.75], [1, 2, 3], [1, 0, 0]).join(',') === '0.75,0.75')
check('-z 面 UV', faceUv([1.25, 2.25, 3], [1, 2, 3], [0, 0, -1]).join(',') === '0.25,0.75')

// 交点正好在方块边界上时也不能出界
let inRange = true
for (const normal of [
  [0, 1, 0],
  [0, -1, 0],
  [1, 0, 0],
  [-1, 0, 0],
  [0, 0, 1],
  [0, 0, -1],
]) {
  for (const point of [
    [0, 0, 0],
    [0.999999, 0.999999, 0.999999],
    [0.5, 0.5, 0.5],
  ]) {
    const [u, v] = faceUv(point, [0, 0, 0], normal)
    if (!(u >= 0 && u <= 1 && v >= 0 && v <= 1)) {
      inRange = false
      console.log('    出界:', normal.join(','), point.join(','), u, v)
    }
  }
}
check('六个面的 UV 都在 0..1', inRange)

// ── 采样 ────────────────────────────────────────────────────────────────
// 2×2 贴图：左上红、右上绿、左下蓝、右下白
const quadPng = makePng(2, 2, (x, y) => {
  if (x === 0 && y === 0) return [255, 0, 0, 255]
  if (x === 1 && y === 0) return [0, 255, 0, 255]
  if (x === 0 && y === 1) return [0, 0, 255, 255]
  return [255, 255, 255, 255]
})
const quad = createTextureStore({ resolve: () => dataUri(quadPng) }).get('quad')
check('贴图解码尺寸', quad && quad.width === 2 && quad.height === 2, quad && `${quad.width}x${quad.height}`)
check('左上取到红', sampleTexture(quad, 0.1, 0.1).join(',') === '255,0,0', String(sampleTexture(quad, 0.1, 0.1)))
check('右上取到绿', sampleTexture(quad, 0.9, 0.1).join(',') === '0,255,0')
check('左下取到蓝', sampleTexture(quad, 0.1, 0.9).join(',') === '0,0,255')
check('右下取到白', sampleTexture(quad, 0.9, 0.9).join(',') === '255,255,255')
check('u=1 不越界', sampleTexture(quad, 1, 1).join(',') === '255,255,255')
check('u=-0.1 不越界', sampleTexture(quad, -0.1, 0).join(',') === '255,0,0')

// 最近邻：0.49 和 0.5 在两个 texel 上
check('最近邻不插值', sampleTexture(quad, 0.49, 0).join(',') === '255,0,0' && sampleTexture(quad, 0.5, 0).join(',') === '0,255,0')

// ── 透明像素兜底 ────────────────────────────────────────────────────────
// 3×1：两个绿的（不透明）+ 一个透明；透明处应返回不透明像素的平均色
const holePng = makePng(3, 1, (x) => (x === 1 ? [0, 0, 0, 0] : [80, 160, 40, 255]))
const hole = createTextureStore({ resolve: () => dataUri(holePng) }).get('hole')
check('透明处退回平均色', sampleTexture(hole, 0.5, 0.5).join(',') === '80,160,40', String(sampleTexture(hole, 0.5, 0.5)))
check('不透明处照常取色', sampleTexture(hole, 0.1, 0.5).join(',') === '80,160,40')

// 全透明贴图：平均色退到灰色，不能崩
const blankPng = makePng(2, 2, () => [0, 0, 0, 0])
const blank = createTextureStore({ resolve: () => dataUri(blankPng) }).get('blank')
check('全透明贴图有兜底色', sampleTexture(blank, 0.5, 0.5).join(',') === '128,128,128')

// ── 生物群系染色 ────────────────────────────────────────────────────────
// 树叶贴图是灰度的（实测 oak_leaves 平均色 144,144,144），不染色树冠就是灰的
check('树叶要染色', blockTint('oak_leaves') !== null && blockTint('spruce_leaves') !== null)
check('草类要染色', blockTint('short_grass') !== null && blockTint('vine') !== null)
check('石头不染色', blockTint('stone') === null && blockTint('oak_planks') === null)
const grey = makePng(1, 1, () => [144, 144, 144, 255])
const leafTex = createTextureStore({ resolve: () => dataUri(grey) }).get('oak_leaves')
const leaf = sampleTexture(leafTex, 0.5, 0.5)
const tint = blockTint('oak_leaves')
const tinted = leaf.map((c, i) => Math.round(c * tint[i]))
check(
  '染完是绿色（g 最大、b 最小）',
  tinted[1] > tinted[0] && tinted[1] > tinted[2],
  tinted.join(','),
)

// ── 缓存与失败处理 ──────────────────────────────────────────────────────
let loads = 0
const store = createTextureStore({
  resolve: (name) => {
    loads++
    return name === 'known' ? dataUri(quadPng) : null
  },
})
const first = store.get('known')
const second = store.get('known')
check('同名只解码一次', loads === 1 && first === second, `loads=${loads}`)
check('没贴图的方块返回 null', store.get('unknown') === null)
check('坏 data URI 不抛异常', createTextureStore({ resolve: () => 'data:image/png;base64,AAAA' }).get('bad') === null)
check('统计能看出来命中与缺失', store.stats.cached === 2 && store.stats.misses === 1, JSON.stringify(store.stats))

// 没有 store 时采样必须安全（渲染里 textures 可能是 null）
check('无贴图采样返回 null', sampleTexture(null, 0.5, 0.5) === null)

console.log(failed === 0 ? '\ntextures.js: 全部通过' : `\ntextures.js: ${failed} 条失败`)
process.exit(failed === 0 ? 0 : 1)
