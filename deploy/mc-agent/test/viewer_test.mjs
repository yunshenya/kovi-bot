// viewer.js 的 PNG 解码与"世界画出来没有"判据。
//
// 跑法：node deploy/mc-agent/test/viewer_test.mjs
import { deflateSync } from 'node:zlib'
import { decodePng, decodePngDataUri } from '../png.js'
import { nonSkyRatio } from '../viewer.js'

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

/**
 * 按指定 filter 编码 PNG（每行可以不同），用来验证解码器对 1–4 号过滤器的处理。
 * Chromium 的截图就用这些过滤器，只测 filter 0 等于没测。
 */
function encodeWithFilters(width, height, rgb, filters) {
  const stride = width * 3
  const raw = Buffer.alloc((stride + 1) * height)
  const paeth = (a, b, c) => {
    const p = a + b - c
    const pa = Math.abs(p - a)
    const pb = Math.abs(p - b)
    const pc = Math.abs(p - c)
    return pa <= pb && pa <= pc ? a : pb <= pc ? b : c
  }
  for (let y = 0; y < height; y++) {
    const filter = filters[y % filters.length]
    const rowStart = y * (stride + 1)
    raw[rowStart] = filter
    for (let i = 0; i < stride; i++) {
      const x = rgb[y * stride + i]
      const a = i >= 3 ? rgb[y * stride + i - 3] : 0
      const b = y > 0 ? rgb[(y - 1) * stride + i] : 0
      const c = y > 0 && i >= 3 ? rgb[(y - 1) * stride + i - 3] : 0
      let value = x
      if (filter === 1) value = x - a
      else if (filter === 2) value = x - b
      else if (filter === 3) value = x - ((a + b) >> 1)
      else if (filter === 4) value = x - paeth(a, b, c)
      raw[rowStart + 1 + i] = value & 0xff
    }
  }
  const ihdr = Buffer.alloc(13)
  ihdr.writeUInt32BE(width, 0)
  ihdr.writeUInt32BE(height, 4)
  ihdr[8] = 8
  ihdr[9] = 2
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk('IHDR', ihdr),
    chunk('IDAT', deflateSync(raw)),
    chunk('IEND', Buffer.alloc(0)),
  ])
}

/** 造调色板 PNG：`indices[y][x]` 是调色板下标。 */
function makePalettePng(width, height, indices, palette, { bitDepth = 8, trns = null } = {}) {
  const out = Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk('IHDR', (() => {
      const ihdr = Buffer.alloc(13)
      ihdr.writeUInt32BE(width, 0)
      ihdr.writeUInt32BE(height, 4)
      ihdr[8] = bitDepth
      ihdr[9] = 3
      return ihdr
    })()),
    chunk('PLTE', Buffer.from(palette.flat())),
  ])
  const rows = []
  for (let y = 0; y < height; y++) {
    const perByte = 8 / bitDepth
    const rowBytes = Math.ceil(width / perByte)
    const row = Buffer.alloc(rowBytes + 1)
    row[0] = 0
    for (let x = 0; x < width; x++) {
      const shift = 8 - bitDepth * ((x % perByte) + 1)
      row[1 + Math.floor(x / perByte)] |= (indices[y][x] & ((1 << bitDepth) - 1)) << shift
    }
    rows.push(row)
  }
  const parts = [out, chunk('IDAT', deflateSync(Buffer.concat(rows)))]
  if (trns) parts.push(chunk('tRNS', Buffer.from(trns)))
  parts.push(chunk('IEND', Buffer.alloc(0)))
  return Buffer.concat(parts)
}

const W = 7
const H = 5
const rgb = Buffer.alloc(W * H * 3)
for (let y = 0; y < H; y++) {
  for (let x = 0; x < W; x++) {
    const i = (y * W + x) * 3
    rgb[i] = (x * 37 + y * 11) & 0xff
    rgb[i + 1] = (x * 5 + y * 53) & 0xff
    rgb[i + 2] = (x * 71 + y * 3) & 0xff
  }
}

// 只测 filter 0 等于没测：Chromium 截图会用 1–4
for (const filter of [0, 1, 2, 3, 4]) {
  const png = encodeWithFilters(W, H, rgb, [filter])
  const decoded = decodePng(png)
  const same =
    decoded.width === W &&
    decoded.height === H &&
    decoded.channels === 3 &&
    Buffer.compare(decoded.data, rgb) === 0
  check(`解码 filter=${filter} 的 PNG 与原像素一致`, same)
}

// 混合过滤器
const mixed = decodePng(encodeWithFilters(W, H, rgb, [0, 1, 2, 3, 4]))
check('混合过滤器也一致', Buffer.compare(mixed.data, rgb) === 0)

// ── 调色板 / 灰度（minecraft-assets 的方块贴图就是调色板 PNG） ─────────────
const palette = [
  [255, 0, 0],
  [0, 255, 0],
  [0, 0, 255],
  [255, 255, 255],
]
const indices = [
  [0, 1],
  [2, 3],
]
const pal8 = decodePng(makePalettePng(2, 2, indices, palette))
check('调色板 PNG 展开成 RGBA', pal8.channels === 4 && pal8.width === 2 && pal8.height === 2)
check('调色板取色正确', [
  [0, 0, 0, 255],
  [1, 0, 1, 255],
  [0, 1, 2, 255],
  [1, 1, 3, 255],
].every(([x, y, index]) => pal8.data[(y * 2 + x) * 4] === palette[index][0]))

// 4 位：一个字节装两个下标
const pal4 = decodePng(makePalettePng(2, 2, indices, palette, { bitDepth: 4 }))
check(
  '4 位调色板解对',
  pal4.data[0] === 255 && pal4.data[4] === 0 && pal4.data[5] === 255,
  Array.from(pal4.data.slice(0, 8)).join(','),
)

// tRNS：下标 1 透明
const palTrns = decodePng(makePalettePng(2, 1, [[0, 1]], palette, { trns: [255, 0] }))
check('tRNS 让指定下标透明', palTrns.data[3] === 255 && palTrns.data[7] === 0, Array.from(palTrns.data).join(','))

// 灰度
const grayPng = Buffer.concat([
  Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
  chunk('IHDR', (() => {
    const ihdr = Buffer.alloc(13)
    ihdr.writeUInt32BE(2, 0)
    ihdr.writeUInt32BE(1, 4)
    ihdr[8] = 8
    ihdr[9] = 0
    return ihdr
  })()),
  chunk('IDAT', deflateSync(Buffer.from([0, 40, 200]))),
  chunk('IEND', Buffer.alloc(0)),
])
const gray = decodePng(grayPng)
check('灰度图展开成 RGBA', gray.channels === 4 && gray.data[0] === 40 && gray.data[4] === 200, Array.from(gray.data).join(','))

// 天空 vs 地面
const skyPng = encodeWithFilters(8, 8, Buffer.alloc(8 * 8 * 3).fill(0).map((_, i) => [196, 214, 240][i % 3]), [0])
check('纯天空图 nonSky 接近 0', nonSkyRatio(skyPng) < 0.05, String(nonSkyRatio(skyPng)))

const groundPng = encodeWithFilters(
  8,
  8,
  Buffer.alloc(8 * 8 * 3).fill(0).map((_, i) => [97, 153, 61][i % 3]),
  [0],
)
check('纯草地 nonSky 接近 1', nonSkyRatio(groundPng) > 0.95, String(nonSkyRatio(groundPng)))

// 一半天空一半地面
const half = Buffer.alloc(8 * 8 * 3)
for (let y = 0; y < 8; y++) {
  for (let x = 0; x < 8; x++) {
    const i = (y * 8 + x) * 3
    const c = y < 4 ? [196, 214, 240] : [97, 153, 61]
    half[i] = c[0]
    half[i + 1] = c[1]
    half[i + 2] = c[2]
  }
}
const halfRatio = nonSkyRatio(encodeWithFilters(8, 8, half, [0]))
check('上半天空下半地面 ≈ 0.5', halfRatio > 0.4 && halfRatio < 0.6, String(halfRatio))

console.log(failed === 0 ? '\nviewer.js: 全部通过' : `\nviewer.js: ${failed} 条失败`)
process.exit(failed === 0 ? 0 : 1)
