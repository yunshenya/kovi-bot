// 方块贴图：从 minecraft-assets 的 16×16 PNG 取色，给光线投射用。
//
// 为什么不直接照搬客户端材质：那要带上整份资源包（几十 MB，还有版权问题）；
// minecraft-assets 是 prismarine 生态里事实标准的贴图来源，按版本提供 16×16
// 方块贴图，够我们贴出"像原版"的画面。
import { decodePngDataUri } from './png.js'

const DEFAULT_SIZE = 16

/** 面向缓存：同一个方块名只解码一次。 */
export function createTextureStore({ resolve, size = DEFAULT_SIZE } = {}) {
  const cache = new Map()
  let hits = 0
  let misses = 0

  /**
   * 取一张贴图。`resolve(name)` 返回 PNG data URI（拿不到就返回 null）。
   * 没有贴图的方块返回 null，调用方退回纯色。
   */
  function get(name) {
    if (cache.has(name)) {
      hits++
      return cache.get(name)
    }
    let texture = null
    try {
      const uri = resolve ? resolve(name) : null
      if (uri) texture = buildTexture(name, uri)
    } catch (error) {
      // 一张贴图坏掉不该毁掉整张画面：当作没有贴图，退回纯色。
      console.error('TEXTURE_FAIL', name, error && error.message ? error.message : String(error))
      texture = null
    }
    cache.set(name, texture)
    if (!texture) misses++
    return texture
  }

  function buildTexture(name, uri) {
    const { width, height, channels, data } = decodePngDataUri(uri)
    if (width <= 0 || height <= 0) throw new Error('贴图尺寸不对')
    // 预先把"不透明像素的平均色"算好：贴图有透明洞（树叶/草）时用它兜底，
    // 免得打出黑洞。
    let r = 0
    let g = 0
    let b = 0
    let opaque = 0
    for (let i = 0; i < width * height; i++) {
      const alpha = channels === 4 ? data[i * channels + 3] : 255
      if (alpha < 128) continue
      r += data[i * channels]
      g += data[i * channels + 1]
      b += data[i * channels + 2]
      opaque++
    }
    const average = opaque
      ? [Math.round(r / opaque), Math.round(g / opaque), Math.round(b / opaque)]
      : [128, 128, 128]
    return { name, width, height, channels, data, average }
  }

  return {
    get,
    size,
    get stats() {
      return { cached: cache.size, hits, misses }
    },
  }
}

/**
 * 命中点 → 贴图 UV（0..1）。
 *
 * 和 Minecraft 的贴图方向保持一致：顶面看 x→u、z→v；侧面 v 从上往下。
 * `point` 是射线与方块的交点（世界坐标），`block` 是该方块所在整数格。
 */
export function faceUv(point, block, normal) {
  const fx = point[0] - block[0]
  const fy = point[1] - block[1]
  const fz = point[2] - block[2]
  if (normal[1] > 0) return [fx, fz]
  if (normal[1] < 0) return [fx, 1 - fz]
  if (normal[0] !== 0) return [fz, 1 - fy]
  return [fx, 1 - fy]
}

// 现代 Minecraft 把树叶/草的贴图做成**灰度**，运行时按生物群系染色。
// 不补这一步，树冠会是一坨灰色（实测就是这样）。
const FOLIAGE_TINT = [0.47, 0.75, 0.35] // 树叶（平原橡树附近）
const GRASS_TINT = [0.57, 0.74, 0.35] // 草/藤/睡莲/甘蔗
const TINTED_GRASS = new Set([
  'grass',
  'short_grass',
  'tall_grass',
  'fern',
  'large_fern',
  'vine',
  'lily_pad',
  'sugar_cane',
])

/** 这块方块要不要按生物群系染色（返回 RGB 乘数或 null）。 */
export function blockTint(name) {
  if (/_leaves$/.test(name)) return FOLIAGE_TINT
  if (TINTED_GRASS.has(name)) return GRASS_TINT
  return null
}

/** 最近邻采样（贴图是 16×16，放大后要保留像素感，不做插值）。 */
export function sampleTexture(texture, u, v) {
  if (!texture) return null
  const x = Math.min(texture.width - 1, Math.max(0, Math.floor(u * texture.width)))
  const y = Math.min(texture.height - 1, Math.max(0, Math.floor(v * texture.height)))
  const i = (y * texture.width + x) * texture.channels
  const alpha = texture.channels === 4 ? texture.data[i + 3] : 255
  if (alpha < 128) return texture.average
  return [texture.data[i], texture.data[i + 1], texture.data[i + 2]]
}
