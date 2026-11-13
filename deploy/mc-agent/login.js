import mineflayer from 'mineflayer'
import fs from 'node:fs'
import path from 'node:path'

const HOST = process.env.MC_HOST || 'minecraft.yunshen.life'
const PORT = Number(process.env.MC_PORT || 25565)
const VERSION = process.env.MC_VERSION || '1.21.11'
const USERNAME = process.env.MC_USERNAME || 'yunxi'
const AUTH_DIR = process.env.MC_AUTH_DIR || path.join(process.env.HOME, '.mc-agent', 'auth')

fs.mkdirSync(AUTH_DIR, { recursive: true, mode: 0o700 })

const bot = mineflayer.createBot({
  host: HOST,
  port: PORT,
  version: VERSION,
  username: USERNAME,
  auth: 'microsoft',
  profilesFolder: AUTH_DIR,
  onMsaCode: (data) => {
    console.log('DEVICE_CODE_URL', data.verification_uri)
    console.log('DEVICE_CODE', data.user_code)
  },
})

bot.once('spawn', () => {
  console.log('SPAWNED', bot.username, JSON.stringify(bot.entity.position))
  setTimeout(() => bot.quit(), 12000)
})
bot.on('error', (e) => console.error('BOT_ERROR', e && e.message ? e.message : String(e)))
bot.on('kicked', (r) => console.error('KICKED', JSON.stringify(r)))
bot.on('end', (r) => { console.log('END', JSON.stringify(r)); process.exit(0) })
