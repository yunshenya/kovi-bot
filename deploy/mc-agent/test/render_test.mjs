// render.js 的单元测试：合成一个假世界，不连服务器。
//
// 跑法：node deploy/mc-agent/test/render_test.mjs
import { inflateSync } from 'node:zlib'
import { writeFileSync } from 'node:fs'
import {
  applyFog,
  cameraBasis,
  createSnapshot,
  faceShade,
  renderFirstPerson,
  skyColor,
  traceRay,
} from '../render.js'

let failed = 0
function check(name, ok, detail) {
  if (ok) console.log(`  ok   ${name}`)
  else {
    failed++
    console.log(`  FAIL ${name}${detail ? ' :: ' + detail : ''}`)
  }
}
const near = (a, b, eps = 1e-6) => Math.abs(a - b) < eps

// ── 假世界 ──────────────────────────────────────────────────────────────
// y<=0 是草地；z=-4 一排石头墙；y=1,z=0 有两格高的木头塔；其余空气。
function fakeWorld() {
  return (x, y, z) => {
    if (y <= 0) return 'grass_block'
    if (z === -4 && y >= 1 && y <= 3) return 'stone'
    if (x === 2 && z === 0 && y === 1) return 'oak_log'
    return 'air'
  }
}

const readBlock = fakeWorld()
const snapshot = createSnapshot({ readBlock, center: [0, 0, 0], radius: 8, height: 6 })

check('快照记录中心', snapshot.center.join(',') === '0,0,0', snapshot.center.join(','))
check('脚下是草方块', snapshot.at(0, 0, 0) === 'grass_block', snapshot.at(0, 0, 0))
check('头顶是空气', snapshot.at(0, 3, 0) === '', snapshot.at(0, 3, 0))
check('墙是石头', snapshot.at(0, 2, -4) === 'stone', snapshot.at(0, 2, -4))
check('塔是原木', snapshot.at(2, 1, 0) === 'oak_log', snapshot.at(2, 1, 0))
check('表外返回空', snapshot.at(999, 999, 999) === '')
check('统计了非空气方块', snapshot.solid > 40, String(snapshot.solid))

// ── 相机基向量 ──────────────────────────────────────────────────────────
const f0 = cameraBasis(0, 0).forward
check('yaw=0 朝 -z（北）', near(f0[0], 0) && near(f0[2], -1), f0.map((v) => v.toFixed(3)).join(','))
const f90 = cameraBasis(Math.PI / 2, 0).forward
check('yaw=90° 朝 -x（西）', near(f90[0], -1) && near(f90[2], 0), f90.map((v) => v.toFixed(3)).join(','))
const fUp = cameraBasis(0, Math.PI / 2).forward
check('pitch=90° 朝上', near(fUp[1], 1), fUp.map((v) => v.toFixed(3)).join(','))
const basisUp = cameraBasis(0, 0).up
check('yaw=0 时 up 朝上（不是朝下）', near(basisUp[1], 1), basisUp.map((v) => v.toFixed(3)).join(','))
const basis = cameraBasis(0.3, 0)
const dot = basis.forward[0] * basis.right[0] + basis.forward[2] * basis.right[2]
check('forward 与 right 正交', Math.abs(dot) < 1e-9, String(dot))

// ── 射线 ────────────────────────────────────────────────────────────────
const eye = [0.5, 2.5, 0.5]
const down = traceRay(snapshot, eye, [0, -1, 0], 32)
check('朝下打到地面', !!down && down.normal.join(',') === '0,1,0', JSON.stringify(down))
check('地面是草方块', down && snapshot.palette.nameOf(down.id) === 'grass_block')
// 眼在 y=2.5，地面方块顶面在 y=1，所以命中距离是 1.5（不是眼高 2.5）
check('命中距离 = 眼高 - 方块顶面', down && near(down.distance, 1.5, 1e-6), down && String(down.distance))

const lookNorth = traceRay(snapshot, eye, [0, 0, -1], 32)
check('朝北打到石墙', !!lookNorth && snapshot.palette.nameOf(lookNorth.id) === 'stone', JSON.stringify(lookNorth))
check('墙的正面法线朝 +z', lookNorth && lookNorth.normal.join(',') === '0,0,1', lookNorth && lookNorth.normal.join(','))

// 木塔只有一格高（y=1），水平射线在 y=2.5 会从它头顶飞过——朝塔中心打才对
const toTower = [2.5 - eye[0], 1.5 - eye[1], 0.5 - eye[2]]
const towerLen = Math.hypot(...toTower)
const lookTower = traceRay(snapshot, eye, toTower.map((v) => v / towerLen), 32)
check('朝木塔打中 oak_log', !!lookTower && snapshot.palette.nameOf(lookTower.id) === 'oak_log', JSON.stringify(lookTower))

const lookUp = traceRay(snapshot, eye, [0, 1, 0], 32)
check('朝上什么都没有', lookUp === null)

// 射线必须停在 maxDist 之内
const far = traceRay(snapshot, [0.5, 200, 0.5], [0, -1, 0], 10)
check('超出 maxDist 不返回命中', far === null)

// ── 明暗与雾 ────────────────────────────────────────────────────────────
const top = faceShade([0, 1, 0])
const bottom = faceShade([0, -1, 0])
const side = faceShade([1, 0, 0])
check('顶面亮于侧面亮于底面', top > side && side > bottom, `${top}/${side}/${bottom}`)
check('雾在近处不改色', applyFog([100, 120, 140], 0, 96).join(',') === '100,120,140')
const fogged = applyFog([100, 120, 140], 96, 96)
check('远处被雾拉向天空色', fogged[2] > 140, fogged.join(','))
// 越往上越"蓝得纯"：b-r 的差更大（地平线偏白，天顶偏深蓝）
check(
  '天空越往上越蓝',
  skyColor(0.9)[2] - skyColor(0.9)[0] > skyColor(-0.1)[2] - skyColor(-0.1)[0],
  `${(skyColor(0.9)[2] - skyColor(0.9)[0]).toFixed(0)} vs ${(skyColor(-0.1)[2] - skyColor(-0.1)[0]).toFixed(0)}`,
)

// ── 整帧渲染 ────────────────────────────────────────────────────────────
const canvas = renderFirstPerson({
  snapshot,
  eye,
  yaw: 0,
  pitch: 0,
  width: 64,
  height: 36,
  fov: 70,
  maxDist: 40,
  hud: { health: 20, food: 18 },
})
check('画布尺寸', canvas.width === 64 && canvas.height === 36)

const png = canvas.toPng()
check('产出合法 PNG', png.subarray(0, 4).equals(Buffer.from([0x89, 0x50, 0x4e, 0x47])))
// 直接读回像素：解码我们自己写的 PNG（IDAT 里是 w*3+1 行）
function decode(pngBuffer) {
  let offset = 8
  let width = 0
  let height = 0
  const idat = []
  while (offset < pngBuffer.length) {
    const length = pngBuffer.readUInt32BE(offset)
    const type = pngBuffer.subarray(offset + 4, offset + 8).toString('ascii')
    const data = pngBuffer.subarray(offset + 8, offset + 8 + length)
    if (type === 'IHDR') {
      width = data.readUInt32BE(0)
      height = data.readUInt32BE(4)
    }
    if (type === 'IDAT') idat.push(data)
    offset += 12 + length
  }
  const raw = inflateSync(Buffer.concat(idat))
  const get = (x, y) => {
    const base = y * (width * 3 + 1) + 1 + x * 3
    return [raw[base], raw[base + 1], raw[base + 2]]
  }
  return { width, height, get }
}
const decoded = decode(png)
check('解码后的尺寸对', decoded.width === 64 && decoded.height === 36)
const topPixel = decoded.get(32, 2)
const bottomPixel = decoded.get(32, 33)
check('画面上方是天空（蓝多于红）', topPixel[2] > topPixel[0], topPixel.join(','))
check('画面下方是地面（绿最多）', bottomPixel[1] > bottomPixel[0] && bottomPixel[1] > bottomPixel[2], bottomPixel.join(','))
// 准星中间是空的（原版也留缺口），所以查十字的手臂
const crosshair = decoded.get(32 + 3, 18)
check('准星画在正中', crosshair.some((c) => c > 200), crosshair.join(','))

// ── 天光 ────────────────────────────────────────────────────────────────
// 假世界：y<=0 草地，z=-4 一排石墙（y=1..3），x=2,z=0 一格原木
check('地面是露天的', snapshot.isSkyOpen(0, 0, 0))
check('墙顶之上是露天的', snapshot.isSkyOpen(0, 4, -4))
check('墙里面的方块不算露天', !snapshot.isSkyOpen(0, 1, -4))

// 头顶加一块盖子 → 下面就不露天了
const roofed = createSnapshot({
  readBlock: (x, y, z) => (y <= 0 ? 'grass_block' : y === 4 && x === 0 && z === 0 ? 'stone' : 'air'),
  center: [0, 0, 0],
  radius: 2,
  height: 6,
})
check('有盖子时下面不露天', !roofed.isSkyOpen(0, 1, 0))
check('盖子这一层仍然露天', roofed.isSkyOpen(0, 4, 0))
check('盖子外面不受影响', roofed.isSkyOpen(2, 1, 2))

// 渲染上要能看出差别：同一个位置、同样朝下看，有盖子的那块地要更暗
function centerPixel(snap, eye) {
  const canvas = renderFirstPerson({
    snapshot: snap,
    eye,
    yaw: 0,
    pitch: -Math.PI / 2,
    width: 8,
    height: 8,
    hud: null,
  })
  return decode(canvas.toPng()).get(4, 4)
}
const litPixel = centerPixel(snapshot, [0.5, 3.5, 0.5])
const darkPixel = centerPixel(roofed, [0.5, 3.5, 0.5])
const sum = (px) => px[0] + px[1] + px[2]
check(
  '洞里的地面比露天暗',
  sum(darkPixel) < sum(litPixel),
  `${darkPixel.join(',')} vs ${litPixel.join(',')}`,
)

// ── 发光方块 ────────────────────────────────────────────────────────────
const withTorch = createSnapshot({
  readBlock: (x, y, z) => {
    if (y <= 0) return 'grass_block'
    if (x === 1 && y === 1 && z === 0) return 'torch'
    if (x === 2 && y === 1 && z === 0) return 'glowstone'
    return 'air'
  },
  center: [0, 0, 0],
  radius: 3,
  height: 3,
})
check('火把被记成光源', withTorch.lights.some((l) => Math.abs(l.x - 1.5) < 0.01 && l.y === 1.5), JSON.stringify(withTorch.lights))
check('萤石被记成光源', withTorch.lights.some((l) => Math.abs(l.x - 2.5) < 0.01), JSON.stringify(withTorch.lights))
check('普通方块不算光源', snapshot.lights.length === 0, String(snapshot.lights.length))

// 洞里放个火把，应该比没火把亮（同一个位置、同样朝下）
const roofedWithTorch = createSnapshot({
  readBlock: (x, y, z) => {
    if (y <= 0) return 'grass_block'
    if (y === 4 && x === 0 && z === 0) return 'stone'
    if (y === 1 && x === 0 && z === 1) return 'torch'
    return 'air'
  },
  center: [0, 0, 0],
  radius: 2,
  height: 6,
})
const torchPixel = centerPixel(roofedWithTorch, [0.5, 3.5, 0.5])
check(
  '火把照亮了洞里的地面',
  sum(torchPixel) > sum(darkPixel),
  `${torchPixel.join(',')} vs ${darkPixel.join(',')}`,
)

// 夜里的画面必须比白天暗（否则"凌晨三点"的截图看着像正午）
const nightCanvas = renderFirstPerson({
  snapshot,
  eye,
  yaw: 0,
  pitch: 0,
  width: 64,
  height: 36,
  hud: null,
  night: true,
})
const nightDecoded = decode(nightCanvas.toPng())
const nightSky = nightDecoded.get(32, 2)
const daySky = decoded.get(32, 2)
check(
  '夜晚天空更暗',
  nightSky[2] < daySky[2] - 60,
  `${nightSky.join(',')} vs ${daySky.join(',')}`,
)
const nightGround = nightDecoded.get(32, 33)
check('夜晚地面也更暗', nightGround[1] < bottomPixel[1], `${nightGround.join(',')} vs ${bottomPixel.join(',')}`)

// 存一张给人看的样张，方便肉眼确认"像不像 Minecraft"
writeFileSync('/tmp/render_synth.png', png)

console.log(failed === 0 ? '\nrender.js: 全部通过（样张 /tmp/render_synth.png）' : `\nrender.js: ${failed} 条失败`)
process.exit(failed === 0 ? 0 : 1)
