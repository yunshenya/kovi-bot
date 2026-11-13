// 极小的 PNG 画布：不引第三方依赖，只用 node:zlib。
//
// 为什么自己写：mineflayer 是纯协议客户端，没有渲染器——它看到的世界是方块
// 数据，不是画面。所以「截图」只能自己画：把身边的方块画成一张俯视地图，
// 她站在中间。这样截图反映的是她**真实看到的数据**（而不是伪造的示意图），
// 也不需要装 headless 浏览器或 GPU 依赖。
import { deflateSync } from 'node:zlib'

const CRC_TABLE = (() => {
  const table = new Int32Array(256)
  for (let n = 0; n < 256; n++) {
    let c = n
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1
    table[n] = c
  }
  return table
})()

function crc32(buf) {
  let c = ~0
  for (const byte of buf) c = CRC_TABLE[(c ^ byte) & 0xff] ^ (c >>> 8)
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

/** RGB 缓冲区 → PNG（8 位真彩，无调色板，无交错）。 */
export function encodePng(width, height, rgb) {
  if (rgb.length !== width * height * 3) throw new Error('rgb 长度不对')
  const stride = width * 3
  const raw = Buffer.alloc((stride + 1) * height)
  for (let y = 0; y < height; y++) {
    raw[y * (stride + 1)] = 0 // 过滤器：None
    rgb.copy(raw, y * (stride + 1) + 1, y * stride, (y + 1) * stride)
  }
  const ihdr = Buffer.alloc(13)
  ihdr.writeUInt32BE(width, 0)
  ihdr.writeUInt32BE(height, 4)
  ihdr[8] = 8 // bit depth
  ihdr[9] = 2 // colour type: truecolour
  const signature = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])
  return Buffer.concat([
    signature,
    chunk('IHDR', ihdr),
    chunk('IDAT', deflateSync(raw, { level: 9 })),
    chunk('IEND', Buffer.alloc(0)),
  ])
}

/** 朴素画布：只够画地图用（像素、矩形、三角、圆点）。 */
export function createCanvas(width, height, background = [24, 26, 32]) {
  const rgb = Buffer.alloc(width * height * 3)
  for (let i = 0; i < width * height; i++) {
    rgb[i * 3] = background[0]
    rgb[i * 3 + 1] = background[1]
    rgb[i * 3 + 2] = background[2]
  }
  const set = (x, y, color) => {
    if (x < 0 || y < 0 || x >= width || y >= height) return
    const i = (y * width + x) * 3
    rgb[i] = color[0]
    rgb[i + 1] = color[1]
    rgb[i + 2] = color[2]
  }
  return {
    width,
    height,
    set,
    fillRect(x, y, w, h, color) {
      for (let dy = 0; dy < h; dy++) for (let dx = 0; dx < w; dx++) set(x + dx, y + dy, color)
    },
    /** 三角形（她的朝向箭头）：用重心坐标判断，不依赖 canvas 库。 */
    triangle(a, b, c, color) {
      const minX = Math.floor(Math.min(a[0], b[0], c[0]))
      const maxX = Math.ceil(Math.max(a[0], b[0], c[0]))
      const minY = Math.floor(Math.min(a[1], b[1], c[1]))
      const maxY = Math.ceil(Math.max(a[1], b[1], c[1]))
      const area = (b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1])
      if (Math.abs(area) < 1e-6) return
      for (let y = minY; y <= maxY; y++) {
        for (let x = minX; x <= maxX; x++) {
          const w0 = ((b[0] - a[0]) * (y - a[1]) - (x - a[0]) * (b[1] - a[1])) / area
          const w1 = ((c[0] - b[0]) * (y - b[1]) - (x - b[0]) * (c[1] - b[1])) / area
          const w2 = ((a[0] - c[0]) * (y - c[1]) - (x - c[0]) * (a[1] - c[1])) / area
          if (w0 >= 0 && w1 >= 0 && w2 >= 0) set(x, y, color)
        }
      }
    },
    dot(cx, cy, radius, color) {
      const r2 = radius * radius
      for (let y = -radius; y <= radius; y++) {
        for (let x = -radius; x <= radius; x++) {
          if (x * x + y * y <= r2) set(cx + x, cy + y, color)
        }
      }
    },
    toPng: () => encodePng(width, height, rgb),
  }
}

function hashName(name) {
  let h = 2166136261
  for (let i = 0; i < name.length; i++) {
    h ^= name.charCodeAt(i)
    h = Math.imul(h, 16777619)
  }
  return h >>> 0
}

/** 已知方块的底色；没有登记的按名字哈希出一个稳定的颜色（不会全黑）。 */
const PALETTE = {
  grass_block: [97, 153, 61],
  short_grass: [110, 165, 70],
  tall_grass: [104, 160, 66],
  dirt: [134, 96, 67],
  coarse_dirt: [122, 88, 61],
  rooted_dirt: [124, 92, 66],
  podzol: [104, 74, 42],
  mycelium: [111, 99, 105],
  farmland: [96, 64, 40],
  stone: [128, 128, 128],
  andesite: [132, 134, 133],
  diorite: [189, 188, 187],
  granite: [152, 103, 85],
  cobblestone: [110, 110, 110],
  deepslate: [80, 80, 84],
  tuff: [108, 109, 102],
  gravel: [126, 120, 116],
  sand: [219, 207, 163],
  sandstone: [216, 203, 155],
  red_sand: [190, 102, 33],
  terracotta: [152, 94, 67],
  water: [58, 108, 205],
  lava: [207, 92, 20],
  ice: [160, 200, 240],
  snow: [240, 240, 250],
  snow_block: [242, 242, 250],
  oak_planks: [162, 130, 78],
  spruce_planks: [114, 84, 48],
  birch_planks: [196, 179, 123],
  oak_log: [102, 81, 50],
  spruce_log: [58, 42, 25],
  birch_log: [216, 215, 210],
  oak_leaves: [52, 108, 44],
  spruce_leaves: [42, 78, 42],
  birch_leaves: [88, 130, 54],
  glass: [200, 220, 230],
  brick: [150, 82, 66],
  stone_bricks: [122, 121, 122],
  mossy_cobblestone: [94, 108, 84],
  crafting_table: [140, 106, 66],
  furnace: [90, 90, 92],
  chest: [150, 112, 62],
  torch: [240, 200, 90],
  lantern: [230, 190, 90],
  white_bed: [220, 220, 230],
  red_bed: [160, 50, 50],
  oak_door: [150, 120, 70],
  oak_fence: [130, 104, 62],
  wheat: [196, 176, 90],
  netherrack: [111, 54, 52],
  obsidian: [24, 18, 36],
}

export function colorFor(name) {
  const key = String(name || '').replace(/^minecraft:/, '')
  if (PALETTE[key]) return PALETTE[key]
  // 同族方块（*_planks / *_leaves / *_ore …）先找后缀族，再退到哈希色。
  const family = key.replace(/^[a-z_]+?_((?:planks|leaves|log|wood|ore|bricks|stairs|slab))/, '$1')
  for (const [known, color] of Object.entries(PALETTE)) {
    if (known.endsWith('_' + family) || known.endsWith(family)) return color
  }
  const h = hashName(key)
  return [70 + (h & 0x5f), 70 + ((h >> 8) & 0x5f), 70 + ((h >> 16) & 0x5f)]
}

/** 按高度差调亮/调暗：高处的方块亮一点，低处暗一点，一眼能看出起伏。 */
export function shade(color, dy) {
  const factor = dy > 0 ? 1 + Math.min(0.35, dy * 0.07) : dy < 0 ? 1 - Math.min(0.45, -dy * 0.09) : 1
  return color.map((c) => Math.max(0, Math.min(255, Math.round(c * factor))))
}

/** 画布上的两个固定配色：她自己、生物。 */
export const MARKER_SELF = [255, 255, 255]
export const MARKER_PLAYER = [90, 200, 255]
export const MARKER_HOSTILE = [235, 70, 70]
export const MARKER_ANIMAL = [140, 220, 120]
export const MARKER_OTHER = [200, 160, 240]
