// map.js 的单元测试：不连服务器、不碰 mineflayer，纯字节与像素断言。
//
// 跑法：node deploy/mc-agent/test/map_test.mjs
import { inflateSync } from 'node:zlib'
import {
  MARKER_HOSTILE,
  MARKER_PLAYER,
  colorFor,
  createCanvas,
  encodePng,
  shade,
} from '../map.js'

let failed = 0
function check(name, ok, detail) {
  if (ok) {
    console.log(`  ok   ${name}`)
  } else {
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

function readPng(png) {
  const signature = png.subarray(0, 8)
  const chunks = []
  let offset = 8
  while (offset < png.length) {
    const length = png.readUInt32BE(offset)
    const type = png.subarray(offset + 4, offset + 8).toString('ascii')
    const data = png.subarray(offset + 8, offset + 8 + length)
    const crc = png.readUInt32BE(offset + 8 + length)
    chunks.push({ type, data, crc, crcOk: crc === crc32(png.subarray(offset + 4, offset + 8 + length)) })
    offset += 12 + length
  }
  return { signature, chunks }
}

// ── PNG 结构 ────────────────────────────────────────────────────────────
const width = 6
const height = 4
const rgb = Buffer.alloc(width * height * 3)
for (let i = 0; i < width * height; i++) {
  rgb[i * 3] = i % 256
  rgb[i * 3 + 1] = 200
  rgb[i * 3 + 2] = 10
}
const png = encodePng(width, height, rgb)
const parsed = readPng(png)
check('PNG 签名', parsed.signature.equals(Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])))
check(
  'chunk 顺序 IHDR/IDAT/IEND',
  parsed.chunks.map((c) => c.type).join(',') === 'IHDR,IDAT,IEND',
  parsed.chunks.map((c) => c.type).join(','),
)
check('全部 chunk 的 CRC 正确', parsed.chunks.every((c) => c.crcOk))
const ihdr = parsed.chunks[0].data
check('宽高写对', ihdr.readUInt32BE(0) === width && ihdr.readUInt32BE(4) === height)
check('8 位真彩（bitDepth=8, colorType=2）', ihdr[8] === 8 && ihdr[9] === 2)
const inflated = inflateSync(parsed.chunks[1].data)
check(
  '像素数据长度 = (w*3+1)*h',
  inflated.length === (width * 3 + 1) * height,
  `${inflated.length} vs ${(width * 3 + 1) * height}`,
)
check('每行过滤器都是 0', Array.from({ length: height }).every((_, y) => inflated[y * (width * 3 + 1)] === 0))
check(
  '像素内容按行序还原',
  // 第 0 行第 0 个像素 = rgb[0..3)；第 1 行第 0 个像素 = rgb[width*3 ..)，行首还有 1 字节过滤器
  inflated.subarray(1, 4).equals(rgb.subarray(0, 3)) &&
    inflated
      .subarray(width * 3 + 1 + 1, width * 3 + 1 + 4)
      .equals(rgb.subarray(width * 3, width * 3 + 3)),
)

// 长度不对必须抛（而不是画出一张歪图）
let threw = false
try {
  encodePng(3, 3, Buffer.alloc(4))
} catch {
  threw = true
}
check('rgb 长度不对时抛错', threw)

// ── 画布 ────────────────────────────────────────────────────────────────
const canvas = createCanvas(5, 5, [0, 0, 0])
canvas.set(1, 1, [255, 0, 0])
canvas.fillRect(2, 0, 2, 2, [0, 255, 0])
canvas.dot(0, 4, 1, [0, 0, 255])
const drawn = readPng(canvas.toPng())
const pixels = inflateSync(drawn.chunks[1].data)
const at = (x, y) => {
  const base = y * (5 * 3 + 1) + 1 + x * 3
  return [pixels[base], pixels[base + 1], pixels[base + 2]]
}
check('set 命中目标像素', at(1, 1).join(',') === '255,0,0', at(1, 1).join(','))
check('fillRect 覆盖矩形', at(3, 1).join(',') === '0,255,0' && at(2, 0).join(',') === '0,255,0')
check('fillRect 不外溢', at(4, 2).join(',') === '0,0,0', at(4, 2).join(','))
check('dot 画在 (0,4)', at(0, 4).join(',') === '0,0,255')

// 越界写不应抛、也不应污染别处
canvas.set(-1, 0, [9, 9, 9])
canvas.set(99, 99, [9, 9, 9])
check('越界写入被忽略', at(0, 0).join(',') === '0,0,0')

// 三角形：给一块 9×9 画布画箭头，中心必须被覆盖、角落必须不被覆盖
const tri = createCanvas(9, 9, [0, 0, 0])
tri.triangle([4, 1], [1, 7], [7, 7], [255, 255, 255])
const triPixels = inflateSync(readPng(tri.toPng()).chunks[1].data)
const triAt = (x, y) => {
  const base = y * (9 * 3 + 1) + 1 + x * 3
  return [triPixels[base], triPixels[base + 1], triPixels[base + 2]]
}
check('三角形覆盖重心附近', triAt(4, 5).join(',') === '255,255,255', triAt(4, 5).join(','))
check('三角形不覆盖角落', triAt(0, 0).join(',') === '0,0,0', triAt(0, 0).join(','))

// ── 配色 ────────────────────────────────────────────────────────────────
check('已知方块用登记色', colorFor('grass_block').join(',') === '97,153,61')
check('去掉 minecraft: 前缀', colorFor('minecraft:dirt').join(',') === '134,96,67')
check('未知方块也有颜色', colorFor('some_weird_block').every((c) => c >= 70))
check('同名方块颜色稳定', colorFor('some_weird_block').join(',') === colorFor('some_weird_block').join(','))
check('不同未知方块颜色不同', colorFor('aaa_block').join(',') !== colorFor('bbb_block').join(','))
check('原木族回落到木头色', colorFor('dark_oak_log').join(',') === colorFor('oak_log').join(','))
check('树叶族回落到树叶色', colorFor('jungle_leaves').join(',') === colorFor('oak_leaves').join(','))

// ── 明暗 ────────────────────────────────────────────────────────────────
const base = [100, 100, 100]
check('高处更亮', shade(base, 2)[0] > base[0])
check('低处更暗', shade(base, -2)[0] < base[0])
check('同高度不变', shade(base, 0).join(',') === '100,100,100')
check('不会溢出 255', shade([250, 250, 250], 5).every((c) => c <= 255))
check('不会低于 0', shade([10, 10, 10], -8).every((c) => c >= 0))

// 标记色互相区分（画在地图上要能分辨）
check(
  '玩家/敌对标记色不同',
  MARKER_PLAYER.join(',') !== MARKER_HOSTILE.join(','),
)

console.log(failed === 0 ? '\nmap.js: 全部通过' : `\nmap.js: ${failed} 条失败`)
process.exit(failed === 0 ? 0 : 1)
