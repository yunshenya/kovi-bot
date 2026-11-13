// PNG 解码：截图判断"世界画出来没有"和读方块贴图都要用。
//
// 支持位深 1/2/4/8、颜色类型 0（灰度）、2（RGB）、3（调色板）、4（灰度+alpha）、
// 6（RGBA），非交错。Chromium 的截图是 RGBA；minecraft-assets 的方块贴图绝大多数
// 是**调色板 PNG**（第一版只认 RGB/RGBA，于是每张方块贴图都解码失败）。
//
// 输出统一成「每像素 channels 字节」：RGB 图 channels=3，其余一律展开成 RGBA。
import { inflateSync } from 'node:zlib'

const CHANNELS_FOR_TYPE = { 0: 1, 2: 3, 3: 1, 4: 2, 6: 4 }

export function decodePng(png) {
  let offset = 8
  let width = 0
  let height = 0
  let bitDepth = 8
  let colorType = 0
  let palette = null
  let transparency = null
  const idat = []

  while (offset + 8 <= png.length) {
    const length = png.readUInt32BE(offset)
    const type = png.subarray(offset + 4, offset + 8).toString('ascii')
    const data = png.subarray(offset + 8, offset + 8 + length)
    if (type === 'IHDR') {
      width = data.readUInt32BE(0)
      height = data.readUInt32BE(4)
      bitDepth = data[8]
      colorType = data[9]
      if (data[10] !== 0) throw new Error('不支持的压缩方法')
      if (data[11] !== 0) throw new Error('不支持的过滤方法')
      if (data[12] !== 0) throw new Error('不支持交错 PNG')
      if (!(colorType in CHANNELS_FOR_TYPE)) throw new Error('不支持的颜色类型 ' + colorType)
      if (![1, 2, 4, 8].includes(bitDepth)) throw new Error('不支持的位深 ' + bitDepth)
      if (colorType !== 0 && colorType !== 3 && bitDepth !== 8) {
        throw new Error('只有灰度和调色板支持低位深')
      }
    } else if (type === 'PLTE') {
      palette = []
      for (let i = 0; i + 2 < data.length; i += 3) {
        palette.push([data[i], data[i + 1], data[i + 2]])
      }
    } else if (type === 'tRNS') {
      transparency = data
    } else if (type === 'IDAT') {
      idat.push(data)
    } else if (type === 'IEND') {
      break
    }
    offset += 12 + length
  }

  if (colorType === 3 && !palette) throw new Error('调色板 PNG 缺 PLTE')
  const raw = inflateSync(Buffer.concat(idat))
  const bytesPerPixel = Math.max(1, Math.ceil((bitDepth * CHANNELS_FOR_TYPE[colorType]) / 8))
  const stride = Math.ceil((width * CHANNELS_FOR_TYPE[colorType] * bitDepth) / 8)

  // 先按原始打包格式解过滤（过滤单位是"字节"，不是像素）
  const packed = Buffer.alloc(stride * height)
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
    const prev = y > 0 ? packed.subarray((y - 1) * stride, y * stride) : null
    const cur = packed.subarray(y * stride, (y + 1) * stride)
    for (let i = 0; i < stride; i++) {
      const a = i >= bytesPerPixel ? cur[i - bytesPerPixel] : 0
      const b = prev ? prev[i] : 0
      const c = prev && i >= bytesPerPixel ? prev[i - bytesPerPixel] : 0
      let value = line[i]
      if (filter === 1) value += a
      else if (filter === 2) value += b
      else if (filter === 3) value += (a + b) >> 1
      else if (filter === 4) value += paeth(a, b, c)
      cur[i] = value & 0xff
    }
  }

  // 再展开成每像素 channels 字节
  const channels = colorType === 2 ? 3 : 4
  const out = Buffer.alloc(width * height * channels)
  const readSample = (rowBase, index) => {
    if (bitDepth === 8) return packed[rowBase + index]
    const perByte = 8 / bitDepth
    const byte = packed[rowBase + Math.floor(index / perByte)]
    const shift = 8 - bitDepth * ((index % perByte) + 1)
    return (byte >> shift) & ((1 << bitDepth) - 1)
  }
  for (let y = 0; y < height; y++) {
    const rowBase = y * stride
    for (let x = 0; x < width; x++) {
      const target = (y * width + x) * channels
      if (colorType === 2) {
        out[target] = packed[rowBase + x * 3]
        out[target + 1] = packed[rowBase + x * 3 + 1]
        out[target + 2] = packed[rowBase + x * 3 + 2]
      } else if (colorType === 6) {
        out[target] = packed[rowBase + x * 4]
        out[target + 1] = packed[rowBase + x * 4 + 1]
        out[target + 2] = packed[rowBase + x * 4 + 2]
        out[target + 3] = packed[rowBase + x * 4 + 3]
      } else if (colorType === 3) {
        const index = readSample(rowBase, x)
        const rgb = palette[index] || [0, 0, 0]
        out[target] = rgb[0]
        out[target + 1] = rgb[1]
        out[target + 2] = rgb[2]
        // 调色板图的 tRNS 是「每个索引的 alpha」
        out[target + 3] = transparency && index < transparency.length ? transparency[index] : 255
      } else if (colorType === 0) {
        const gray = readSample(rowBase, x)
        const scale = bitDepth === 8 ? 1 : 255 / ((1 << bitDepth) - 1)
        const value = Math.round(gray * scale)
        out[target] = value
        out[target + 1] = value
        out[target + 2] = value
        out[target + 3] =
          transparency && transparency.length >= 2 && gray === transparency.readUInt16BE(0) ? 0 : 255
      } else {
        // 4：灰度 + alpha
        const gray = packed[rowBase + x * 2]
        out[target] = gray
        out[target + 1] = gray
        out[target + 2] = gray
        out[target + 3] = packed[rowBase + x * 2 + 1]
      }
    }
  }
  return { width, height, channels, data: out }
}

/** `data:image/png;base64,...` → 像素。 */
export function decodePngDataUri(uri) {
  const comma = String(uri || '').indexOf(',')
  if (!uri || !uri.startsWith('data:image/png;base64,') || comma < 0) {
    throw new Error('不是 PNG data URI')
  }
  return decodePng(Buffer.from(uri.slice(comma + 1), 'base64'))
}
