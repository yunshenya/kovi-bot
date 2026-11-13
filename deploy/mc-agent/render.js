// 第一人称视图：在她眼睛的位置做体素光线投射。
//
// 为什么是这个方案：mineflayer 是协议机器人，没有渲染器、没有窗口。要和真客户端
// 一模一样的画面，只能上 prismarine-viewer + headless Chromium（约 300MB 依赖）；
// 不引依赖又能出「第一人称视角」的办法，就是自己把身边的方块读成一张体素表，
// 然后从眼睛发出的射线逐格走一遍——也就是这张图。
//
// 它没有材质贴图（方块用近似色），但透视、朝向、遮挡、天空、雾、HUD 都是真的。
import { colorFor, createCanvas } from './map.js'
import { blockTint, faceUv, sampleTexture } from './textures.js'

/** 方块 id 表：把名字压成 int16，射线里只比整数。 */
function makePalette() {
  const names = ['']
  const index = new Map([['', 0]])
  return {
    idOf(name) {
      if (index.has(name)) return index.get(name)
      const id = names.length
      names.push(name)
      index.set(name, id)
      return id
    },
    nameOf(id) {
      return names[id] || ''
    },
    count: () => names.length,
  }
}

const AIR = new Set(['air', 'cave_air', 'void_air'])

/**
 * 把身边 region 读成一张体素表。
 *
 * `readBlock(x, y, z)` 返回方块名（读不到给 'air'）。读一次比在射线里逐格调
 * mineflayer 的 blockAt 快两个数量级。
 */
export function createSnapshot({ readBlock, center, radius = 24, height = 12 }) {
  const w = radius * 2 + 1
  const h = height * 2 + 1
  const cells = new Int16Array(w * h * w)
  const palette = makePalette()
  const [cx, cy, cz] = center.map(Math.floor)
  let solid = 0
  for (let dy = 0; dy < h; dy++) {
    for (let dz = 0; dz < w; dz++) {
      for (let dx = 0; dx < w; dx++) {
        const name = readBlock(cx + dx - radius, cy + dy - height, cz + dz - radius) || 'air'
        const key = AIR.has(name) ? '' : name
        const id = key ? palette.idOf(key) : 0
        if (id) solid++
        cells[(dy * w + dz) * w + dx] = id
      }
    }
  }
  // 发光方块：截图里要有"火把照亮周围"的感觉。数量很少（她身边通常 0–3 个），
  // 直接当点光源算，比做完整光照传播便宜得多。
  const LIGHT_NAMES = /(torch|lantern|glowstone|shroomlight|lava|magma|campfire|fire|sea_lantern|jack_o_lantern)/
  const lights = []
  for (let dy = 0; dy < h; dy++) {
    for (let dz = 0; dz < w; dz++) {
      for (let dx = 0; dx < w; dx++) {
        const id = cells[(dy * w + dz) * w + dx]
        if (!id) continue
        const name = palette.nameOf(id)
        if (name === 'lava' || LIGHT_NAMES.test(name)) {
          lights.push({
            x: cx + dx - radius + 0.5,
            y: cy + dy - height + 0.5,
            z: cz + dz - radius + 0.5,
            power: name === 'lava' ? 0.7 : 1,
          })
          if (lights.length >= 48) break
        }
      }
    }
  }

  // 每列最高的实心方块（快照内坐标）。她在地下时，头顶的方块会挡住天光——
  // 没有这张表，地洞里和露天一样亮，画面就"不对味"了。
  const skyTop = new Int16Array(w * w).fill(-1)
  for (let dz = 0; dz < w; dz++) {
    for (let dx = 0; dx < w; dx++) {
      for (let dy = h - 1; dy >= 0; dy--) {
        if (cells[(dy * w + dz) * w + dx] !== 0) {
          skyTop[dz * w + dx] = dy
          break
        }
      }
    }
  }
  return {
    w,
    h,
    radius,
    height,
    center: [cx, cy, cz],
    cells,
    palette,
    solid,
    skyTop,
    lights,
    /** 这块头顶有没有露天（没有实心方块压着）。 */
    isSkyOpen(x, y, z) {
      const dx = Math.floor(x) - cx + radius
      const dy = Math.floor(y) - cy + height
      const dz = Math.floor(z) - cz + radius
      if (dx < 0 || dz < 0 || dx >= w || dz >= w || dy >= h) return true
      const top = skyTop[dz * w + dx]
      return top < 0 || dy >= top
    },
    /** 世界坐标 → 方块名（越界返回 ''）。 */
    at(x, y, z) {
      const dx = Math.floor(x) - cx + radius
      const dy = Math.floor(y) - cy + height
      const dz = Math.floor(z) - cz + radius
      if (dx < 0 || dy < 0 || dz < 0 || dx >= w || dy >= h || dz >= w) return ''
      return palette.nameOf(cells[(dy * w + dz) * w + dx])
    },
    /** 表内坐标 → id（不越界检查，射线自己管）。 */
    cellAt(dx, dy, dz) {
      return cells[(dy * w + dz) * w + dx]
    },
  }
}

/** 相机基向量。mineflayer 的 yaw：前方 = (-sin yaw, -cos yaw)，pitch 抬头为正。 */
export function cameraBasis(yaw, pitch) {
  const cy = Math.cos(yaw)
  const sy = Math.sin(yaw)
  const cp = Math.cos(pitch)
  const sp = Math.sin(pitch)
  // forward / right / up（右手系，y 向上）
  const forward = [-sy * cp, sp, -cy * cp]
  const right = [cy, 0, -sy]
  // up = right × forward：yaw=0 时 forward=(0,0,-1)、right=(1,0,0)，up 必须是 (0,1,0)。
  // （写成 forward × right 会得到 (0,-1,0)，整张图上下颠倒——第一版就是这么翻的。）
  const up = [
    right[1] * forward[2] - right[2] * forward[1],
    right[2] * forward[0] - right[0] * forward[2],
    right[0] * forward[1] - right[1] * forward[0],
  ]
  return { forward, right, up }
}

/**
 * Amanatides & Woo 体素步进：沿射线走格子，碰到非空气就停。
 * 返回 {id, normal} 或 null（一路走到 maxDist 都没碰到）。
 */
export function traceRay(snapshot, origin, dir, maxDist = 96) {
  const { w, h, radius, height, center } = snapshot
  const [cx, cy, cz] = center
  let x = Math.floor(origin[0])
  let y = Math.floor(origin[1])
  let z = Math.floor(origin[2])
  const stepX = dir[0] > 0 ? 1 : dir[0] < 0 ? -1 : 0
  const stepY = dir[1] > 0 ? 1 : dir[1] < 0 ? -1 : 0
  const stepZ = dir[2] > 0 ? 1 : dir[2] < 0 ? -1 : 0
  const tx = stepX === 0 ? Infinity : ((stepX > 0 ? x + 1 - origin[0] : origin[0] - x) / Math.abs(dir[0]))
  const ty = stepY === 0 ? Infinity : ((stepY > 0 ? y + 1 - origin[1] : origin[1] - y) / Math.abs(dir[1]))
  const tz = stepZ === 0 ? Infinity : ((stepZ > 0 ? z + 1 - origin[2] : origin[2] - z) / Math.abs(dir[2]))
  let tMaxX = tx
  let tMaxY = ty
  let tMaxZ = tz
  const dX = stepX === 0 ? Infinity : 1 / Math.abs(dir[0])
  const dY = stepY === 0 ? Infinity : 1 / Math.abs(dir[1])
  const dZ = stepZ === 0 ? Infinity : 1 / Math.abs(dir[2])
  let normal = [0, 0, 0]
  let travelled = 0
  for (let i = 0; i < maxDist * 3; i++) {
    const dx = x - cx + radius
    const dy = y - cy + height
    const dz = z - cz + radius
    if (dx < 0 || dy < 0 || dz < 0 || dx >= w || dy >= h || dz >= w) return null
    const id = snapshot.cellAt(dx, dy, dz)
    if (id !== 0) {
      return {
        id,
        normal,
        distance: travelled,
        x,
        y,
        z,
        // 交点：origin + dir * travelled（贴图 UV 要用它的步进小数部分）
        point: [
          origin[0] + dir[0] * travelled,
          origin[1] + dir[1] * travelled,
          origin[2] + dir[2] * travelled,
        ],
      }
    }
    if (tMaxX < tMaxY && tMaxX < tMaxZ) {
      x += stepX
      travelled = tMaxX
      tMaxX += dX
      normal = [-stepX, 0, 0]
    } else if (tMaxY < tMaxZ) {
      y += stepY
      travelled = tMaxY
      tMaxY += dY
      normal = [0, -stepY, 0]
    } else {
      z += stepZ
      travelled = tMaxZ
      tMaxZ += dZ
      normal = [0, 0, -stepZ]
    }
    if (travelled > maxDist) return null
  }
  return null
}

/** 面的明暗：顶面最亮，底面最暗——和 Minecraft 的光照直觉一致。 */
export function faceShade(normal) {
  if (normal[1] > 0) return 1
  if (normal[1] < 0) return 0.45
  if (normal[0] !== 0) return 0.74
  return 0.86
}

/** 天空：地平线偏白蓝，天顶深蓝；夜里换成深蓝黑。 */
export function skyColor(dirY, night = false) {
  const t = Math.max(0, Math.min(1, dirY * 1.6 + 0.25))
  if (night) {
    return [Math.round(26 - 10 * t), Math.round(34 - 12 * t), Math.round(62 - 20 * t)]
  }
  return [Math.round(196 - 96 * t), Math.round(220 - 70 * t), Math.round(245 - 30 * t)]
}

/** 距离雾：远处的方块往天空色靠，画面才有纵深。 */
export function applyFog(rgb, distance, maxDist) {
  const f = Math.min(0.85, Math.max(0, (distance - 24) / (maxDist - 24)))
  const sky = [196, 214, 240]
  return [
    Math.round(rgb[0] + (sky[0] - rgb[0]) * f),
    Math.round(rgb[1] + (sky[1] - rgb[1]) * f),
    Math.round(rgb[2] + (sky[2] - rgb[2]) * f),
  ]
}

/** 每个方块一点固定的色噪，避免大片纯色看起来像色块。 */
function blockJitter(x, y, z) {
  let h = (x * 374761393 + y * 668265263 + z * 2147483647) | 0
  h = (h ^ (h >>> 13)) * 1274126177
  return 1 + (((h ^ (h >>> 16)) & 0xff) / 255 - 0.5) * 0.08
}

/**
 * 渲染第一人称视图。
 *
 * `eye` 是眼睛位置（脚 + 1.62），`yaw/pitch` 用 mineflayer 的约定。
 */
export function renderFirstPerson({
  snapshot,
  eye,
  yaw,
  pitch,
  width = 480,
  height = 270,
  fov = 70,
  maxDist = 96,
  hud = null,
  night = false,
  textures = null,
}) {
  const canvas = createCanvas(width, height, [12, 14, 20])
  const { forward, right, up } = cameraBasis(yaw, pitch)
  const tanHalf = Math.tan((fov * Math.PI) / 360)
  const aspect = width / height
  const { w, radius, height: snapH, center } = snapshot
  const cy = center[1]
  for (let py = 0; py < height; py++) {
    // 屏幕上方为正：pixel y 向下，所以 ndc y 取反
    const ndcY = (1 - (2 * (py + 0.5)) / height) * tanHalf
    for (let px = 0; px < width; px++) {
      const ndcX = ((2 * (px + 0.5)) / width - 1) * tanHalf * aspect
      const dir = [
        forward[0] + right[0] * ndcX + up[0] * ndcY,
        forward[1] + right[1] * ndcX + up[1] * ndcY,
        forward[2] + right[2] * ndcX + up[2] * ndcY,
      ]
      const len = Math.hypot(dir[0], dir[1], dir[2]) || 1
      dir[0] /= len
      dir[1] /= len
      dir[2] /= len
      const hit = traceRay(snapshot, eye, dir, maxDist)
      let rgb
      if (!hit) {
        rgb = skyColor(dir[1], night)
      } else {
        const name = snapshot.palette.nameOf(hit.id)
        // 有贴图就用贴图（16×16 最近邻），没有就退回纯色。
        const texture = textures ? textures.get(name) : null
        let base = colorFor(name)
        if (texture) {
          const [u, v] = faceUv(hit.point, [hit.x, hit.y, hit.z], hit.normal)
          const texel = sampleTexture(texture, u, v)
          if (texel) {
            // 树叶/草的贴图是灰度，靠生物群系染色才是绿色
            const tint = blockTint(name)
            base = tint
              ? texel.map((c, i) => Math.max(0, Math.min(255, Math.round(c * tint[i]))))
              : texel
          }
        }
        const shadeFactor = faceShade(hit.normal) * (texture ? 1 : blockJitter(hit.x, hit.y, hit.z))
        // 天光：露天的方块按昼夜给足光，埋在里面/洞里的压暗（留个下限，
        // 否则夜里的地洞截图是一片纯黑，主人什么也看不出来）
        const open = snapshot.isSkyOpen(hit.x, hit.y, hit.z)
        let ambient = night ? (open ? 0.5 : 0.34) : open ? 1 : 0.6
        // 附近的火把/岩浆再补一点
        if (snapshot.lights && snapshot.lights.length) {
          let boost = 0
          for (const light of snapshot.lights) {
            const dx = hit.point[0] - light.x
            const dy = hit.point[1] - light.y
            const dz = hit.point[2] - light.z
            const d2 = dx * dx + dy * dy + dz * dz
            if (d2 > 100) continue
            boost += (light.power * 1.6) / (1 + d2 * 0.35)
          }
          ambient += Math.min(0.9, boost)
        }
        let lit = base.map((c) => Math.max(0, Math.min(255, Math.round(c * shadeFactor * ambient))))
        if (name === 'water') {
          // 水面半透：往天空色混一点，看着像水
          lit = lit.map((c, i) => Math.round(c * 0.65 + [90, 150, 225][i] * 0.35))
        }
        rgb = applyFog(lit, hit.distance, maxDist)
      }
      canvas.set(px, py, rgb)
    }
  }
  if (hud) drawHud(canvas, hud, snapshot, yaw)
  return canvas
}

/**
 * 左上角小地图（和真截图一个位置）。
 *
 * 只在画布够大时画：小画布上它会盖住准星和血条，那还不如不画。
 */
export function drawMinimap(canvas, snapshot, yaw) {
  const { width, height } = canvas
  const mm = Math.min(72, Math.floor(Math.min(width, height) / 3))
  if (mm < 24) return false
  const mmX = 6
  const mmY = 6
  const { w, h, cells, palette } = snapshot
  const cellPx = Math.max(1, Math.floor(mm / w))
  const span = w * cellPx
  for (let dz = 0; dz < w; dz++) {
    for (let dx = 0; dx < w; dx++) {
      let name = ''
      for (let dy = h - 1; dy >= 0; dy--) {
        const id = cells[(dy * w + dz) * w + dx]
        if (id) {
          name = palette.nameOf(id)
          break
        }
      }
      const color = name ? colorFor(name) : [30, 34, 42]
      canvas.fillRect(mmX + dx * cellPx, mmY + dz * cellPx, cellPx, cellPx, color)
    }
  }
  for (let i = 0; i <= span; i++) {
    canvas.set(mmX + i, mmY - 1, [220, 220, 220])
    canvas.set(mmX + i, mmY + span, [220, 220, 220])
    canvas.set(mmX - 1, mmY + i, [220, 220, 220])
    canvas.set(mmX + span, mmY + i, [220, 220, 220])
  }
  // 她自己：白点 + 朝向短线
  const midX = mmX + Math.floor(span / 2)
  const midZ = mmY + Math.floor(span / 2)
  canvas.fillRect(midX - 1, midZ - 1, 3, 3, [255, 255, 255])
  const fx = -Math.sin(yaw)
  const fz = -Math.cos(yaw)
  for (let i = 1; i <= 5; i++) {
    canvas.set(Math.round(midX + fx * i), Math.round(midZ + fz * i), [255, 255, 255])
  }
  return true
}

/** HUD：准星永远画；血量/饱食/快捷栏要够高；小地图要够大。 */
export function drawHud(canvas, hud, snapshot, yaw) {
  const { width, height } = canvas
  const cx = Math.floor(width / 2)
  const cy = Math.floor(height / 2)

  // 先画小地图：它占左上角，后画的准星/血条才不会被它盖住。
  if (snapshot) drawMinimap(canvas, snapshot, yaw)

  // 准星（原版中间是空的，只有四条手臂）
  for (let i = -4; i <= 4; i++) {
    if (Math.abs(i) < 2) continue
    canvas.set(cx + i, cy, [255, 255, 255])
    canvas.set(cx, cy + i, [255, 255, 255])
  }

  // 血条/饱食度/快捷栏：画布太矮就没地方放，宁可不画。
  if (height < 80) return
  const hearts = Math.max(0, Math.min(20, Math.round(hud.health ?? 20)))
  const heartY = height - 34
  for (let i = 0; i < 10; i++) {
    const filled = hearts - i * 2
    const color = filled > 0 ? [220, 40, 40] : [60, 20, 20]
    canvas.fillRect(8 + i * 9, heartY, 7, 6, color)
    if (filled === 1) canvas.fillRect(8 + i * 9 + 4, heartY, 3, 6, [60, 20, 20])
  }
  const food = Math.max(0, Math.min(20, Math.round(hud.food ?? 20)))
  for (let i = 0; i < 10; i++) {
    const color = food - i * 2 >= 1 ? [200, 160, 70] : [70, 55, 30]
    canvas.fillRect(width - 15 - i * 9, heartY, 7, 6, color)
  }
  const slotSize = 20
  const slots = Math.min(9, Math.floor((width - 8) / slotSize))
  const barW = slots * slotSize
  const barX = Math.floor((width - barW) / 2)
  const barY = height - 24
  canvas.fillRect(barX - 1, barY - 1, barW + 2, 22, [30, 30, 30])
  for (let i = 0; i < slots; i++) {
    canvas.fillRect(barX + i * slotSize, barY, slotSize - 2, 20, [110, 110, 110])
    canvas.fillRect(barX + i * slotSize + 1, barY + 1, slotSize - 4, 18, [150, 150, 150])
  }
  const slot = Math.max(0, Math.min(slots - 1, hud.hotbarSlot ?? 0))
  canvas.fillRect(barX + slot * slotSize - 1, barY - 2, slotSize, 2, [255, 255, 255])
  canvas.fillRect(barX + slot * slotSize - 1, barY + 21, slotSize, 2, [255, 255, 255])
}
