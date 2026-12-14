# QQ 实时语音通话

> **状态：** 运维 · 2026-11-05 · 默认关闭 · 依赖仓库外的 NapCat AV 桥与本机语音服务

对方给机器人 QQ 打语音电话时，芸汐自动接听，用她自己的私设、长期记忆和同一个模型
说话；对方插话会打断她；挂断后这轮对话留在私聊记忆里。

这一版是**精简重建**：旧实现（2026-11-03 随 legacy 引擎退役）依赖一整套已被删除的
Core 回合运行时；现在通话回合直接走 surf 的 agent loop，语音链路复用桥、PulseAudio
与 ONNX 语音服务。

## 前置条件（都在仓库之外）

1. **NapCat AV 桥**——来电信令、自动接听、隔离的 PulseAudio 虚拟设备；
2. **本机语音服务**——中文识别与合成，见
   [`tools/speech-service/README.md`](../tools/speech-service/README.md)。

桥提供三个虚拟设备：

| 设备 | 方向 | 用途 |
|---|---|---|
| `maibot_qq_speaker.monitor` | 采集 | QQ 把对端声音播到这里，我们读它的 monitor |
| `maibot_qq_mic` | 播放 | 我们把芸汐的声音播到这里 |
| `maibot_qq_mic_source` | 采集 | QQ 把它当作默认麦克风 |

## 数据流

```
QQ 来电
  └─ 桥自动接听 → GET /v1/calls/current 的 phase = "connected"
       └─ kovi-bot 的 qq_call 模块开始一次通话会话

  对端说话 ─► parec（16 kHz 单声道 S16LE）
                └─ 能量 VAD 切句（30 ms 帧、自适应噪声底）
                     └─ POST /v1/asr → 文本
                          └─ surf 回合（私聊人设 + 记忆 + 模型）
                               └─ POST /v1/tts → 流式 PCM
                                    └─ pacat → maibot_qq_mic → 对端听到
```

## 开启

```toml
[qq_call]
enabled = true
bridge_token_file = "/home/ubuntu/.local/share/maibot-qq-voice-call/runtime/control.token"
pulse_server = "unix:/home/ubuntu/napcat-qq-call/bridge/runtime/pulse/native"
pulse_cookie = "/home/ubuntu/.config/pulse/cookie"
capture_device = "maibot_qq_speaker.monitor"
playback_device = "maibot_qq_mic"
greeting = "喂，我在的，怎么啦？"
telephony = true
idle_prompt = "喂？还在吗？"
# 打断预览识别；留空则回到「只靠 1.2 秒硬打断」的旧行为。
asr_preview_url = "http://127.0.0.1:6120/v1/asr/preview"
allowed_callers = []
```

`allowed_callers` 为空时只有主管理员能打进来；主管理员由 Kovi 的 `get_main_admin()`
给出，不受名单影响。两个 HTTP 地址（桥、语音服务）必须是回环地址——桥的请求头带着
控制 token，语音服务读的是通话原声。

## 对话行为

- **接听即开口**：进房后先出声，不用等对方先说话。有近期聊天记录时，先用一句
  模型生成的上下文开场白（「上次说的那家店去了吗」），最多等 1.5 秒；超时、
  失败或没有历史就播固定的 `greeting`。生成期间对方的第一个字会留在采集缓冲
  里（约 2.9 秒），不会丢。
- **口语化**：电话回合的提示词要求短句、允许「嗯/啊/那个」这类语气词、句尾用
  「呀/啦/嘛」；句间停顿在 80~220 ms 之间随机抖动，固定停顿听起来像机器。
- **回合**：识别文本被当成一条私聊消息写进 `private:<QQ>` 会话，再跑 surf 的 agent
  loop；她的回复被电话端口截走，不会同时出现在 QQ 聊天窗口里。
- **打断**：默认是连续 40 帧（1.2 秒）高能量人声 + 4 dB 余量的硬打断——
  参考项目 maibot-qq-voice-call 用 18 帧（540 ms），实测仍会被「嗯/哎/对」这类
  接话截停。另有一条可选的预览门控（`asr_preview_url`）：软打断 300 ms 时先跑
  一次短窗口识别，「嗯/对」不打断、实词才提前停。**默认关闭**：实测 0.6~0.9 秒
  的音频上 SenseVoice 不稳定（「你好」→「没有」，静音 →「没。」），提前停容易
  误伤；等换成流式模型再默认打开。预览失败或超时只是回到硬打断，不影响通话。
  被打断的那句话已经写进 surf 历史（模型确实生成过），但对方没听完。
- **回声**：她播报时，对端外放的声音会从对方麦克风绕回来，被 ASR 识别成一句
  像样的问句（实测「能听懂呀」→「能不能听懂？」），同一句话就会得到两次回复。
  两层处理：写播放流时把起录门槛抬高 12 dB（真打断仍走 1.2 秒硬阈值，不受
  影响）；同一句在 15 秒内第二次出现直接跳过，日志记为「跳过重复语音
  （多半是对端回声）」。彻底解决需要声学回声消除，当前没有——如果对方一直
  外放且音量很大，仍可能漏一两次。
- **VAD 预筛**：整段语音先过 Silero VAD（`POST /v1/vad`），判定没人声就直接丢弃——
  键盘声、咳嗽、电视声经常被 ASR 补全成一句像话的短句，然后得到一次莫名其妙的
  回复。VAD 不可用时放行，不阻塞通话。能量 VAD 仍是实时起录/打断的快路径，
  模型 VAD 只做整段复核。
- **句尾**：12 帧（360 ms）静音就切句；旧实现是 1.2 s，电话里会明显慢半拍。
- **冷场**：对方超过 `idle_prompt_seconds`（默认 8 s）没说话、她也没在说话时，
  主动出声一句（默认「喂？还在吗？」），最多 `idle_prompt_max`（默认 2）次；
  用完就安静等对方开口，不反复追问。`idle_prompt` 留空即关闭。
- **挂断**：桥的阶段离开 `connected` 即结束；通话超过 `max_call_seconds` 会主动请求
  桥挂断。
- **工具**：通话回合里她仍能查时间、记忆等；`qq_send_message` 这类发送工具的输出
  会被电话端口收集成台词，不会真的发消息。

## 声线与延迟

声音由 `tools/speech-service` 决定，机器人只读 `X-Sample-Rate`。换声线只改语音服务
的启动参数，不用重新发布机器人：

- **火山豆包语音合成 2.0 流式**（当前电话用，6140）：v3 NDJSON 流式，首块 0.6 秒；`zh_female_wenrouxiaoya_uranus_bigtts`（温柔小雅）；失败回退本地；
- **ZipVoice 克隆**（6120，回退/唱歌）：参考音 5~15 秒 + 逐字文本；
- **Matcha**（最快，RTF ≈ 0.1）：`--tts-kind matcha`；
- **VITS**（最稳，旧声线）：`--tts-kind vits`。

实测（4 核 / 3.7 GB，`--threads 4`，2 步蒸馏）：

| 后端 | 首块音频 | 持续 RTF |
|---|---|---|
| ZipVoice（3.5 s 参考音） | 0.7–0.9 s | 0.45 |
| Matcha | < 0.3 s | 0.11 |
| VITS | ~0.6 s | 0.30 |

ZipVoice 的参考音越长，每次合成越慢（6.8 s 参考音 RTF 升到 ~1.0）；打电话用的参考音
建议裁到 4~5 秒。`--tts-num-steps 2` 比 4 快一半，音质差异需要自己听一遍再定。

## 电话音效

`telephony = true`（默认）时，播放前在机器人进程内过一条滤镜链：

- 抗混叠低通后重采样到 8 kHz——真电话是窄带，高采样率的清晰合成音反而不像电话；
- 300 Hz 高通去掉低频隆隆声；
- -18 dBFS、3:1 的轻压缩，让轻声和大声更接近真人的电话音量；
- 混入 -50 dBFS 白噪，模拟线路底噪。

整条链是 Rust 实现，不引入 sox/ffmpeg，`pacat` 直接按 8 kHz 打开。语音消息
（`qq_send_voice`）不经过这条链，仍然是全带宽。

代价是清晰度下降——这是刻意的（更像电话），但如果你就想听清楚，把 `telephony`
关掉即可。

## 首包与分句

回复按**第一个句末标点**切成两段：第一段先合成先播，剩下的在播第一段时用独立
任务并行合成，中间补 120 ms 换气。首包只等一句话而不是等整段；韵律上只在句间
断一次，不会把逗号念碎。被打断时两段一起停，剩下的合成任务直接取消。

## QQ 语音条

### 收听

`qq_voice.transcribe_incoming` 省略时跟随 `qq_voice.enabled`。可以单独设为 `true`
只收听，或设为 `false` 只发送。收听复用 `qq_call.asr_url` 和 `qq_call.asr_timeout_secs`，
语音电话可以保持关闭。识别服务必须在本机回环地址上。

已允许的私聊和群聊收到新语音后，机器人先检查发送者和会话权限，再向 NapCat
请求 `get_record` 的 WAV 数据。原始音频在机器人进程中只经过内存，转写文字随会话保存，
模型会看到 `[语音转写]` 标记。群里语音叫名可触发原有唤醒规则。语音指令与文字使用同一套
QQ 身份及权限判断，主人可以用语音下令。语音识别可能听错，尤其是人名和数字。

每条消息最多处理 4 段语音，取音频和识别共用 15 秒。最多并行识别 2 段。
每段 WAV 最长 120 秒，最大 12 MiB，须为 8–48 kHz 的单声道 16 位 PCM。
NapCat 未返回 Base64 音频、识别为空或超时时，原位置保留 `[语音]`，其他消息段照常处理。
不会自动补听历史语音。当前消息最多保留 2,000 字，进入近期历史后展示前 200 字。

### 发送（`qq_send_voice`）

除了实时通话，她还能把一句话用 QQ 语音条发出来：模型调用 `qq_send_voice`，宿主
把文本送本机 TTS 合成 WAV，写进双方共享的暂存目录，再以 OneBot 的 `record` 段交给
NapCat（NapCat 自己转 silk）。配置在 `[qq_voice]`：

```toml
[qq_voice]
enabled = true
tts_url = "http://127.0.0.1:6120/v1/tts"
sample_rate = 24000
max_chars = 80
staging_dir = "/home/ubuntu/napcat-qq-call/voice-stage"
napcat_staging_dir = "/app/qq-call/voice-stage"
keep_files = 32
```

- 两种后端，改 `tts_url` 即可切换：
  - 本地 TTS（6120）：4 步/整句，秒级生成，离线可用；
  - Seed-Audio（6130，`/api/v3/tts/create`）：云端场景生成，音色更接近真人，
    但一条 5~15 秒的语音要 10~60 秒，只适合语音消息，不适合通话。
- 暂存目录必须「机器人能写、NapCat 能读」。容器部署时它是同一个目录的两个视角：
  宿主机 `/home/ubuntu/napcat-qq-call/voice-stage` ↔ 容器 `/app/qq-call/voice-stage`
  （桥已经把这个目录挂在容器里的 `/app/qq-call` 下）。
- 单条默认最多 150 字，超出截断；保留最近 32 个 WAV。
- 本地后端走「高质量模式」：ZipVoice 4 步、整句生成（不按逗号切开，韵律上下文
  更完整）、句末 250 ms / 逗号 120 ms 停顿。通话仍用 2 步 + 逐逗号切，保首块延迟。
- Seed-Audio 后端一次请求生成整条消息（不分句，避免音色/底噪在句间漂移）；
  它返回 MP3，由语音服务解码成 PCM，机器人无感。
- 合成或落盘失败时工具返回错误，模型应改用文字发送——语音是表达方式，不该把回复弄丢。

## 排查

```bash
# 桥当前状态（需要 token）
TOKEN=$(cat ~/.local/share/maibot-qq-voice-call/runtime/control.token)
curl -s -H "Authorization: Bearer $TOKEN" http://127.0.0.1:6110/v1/calls/current

# 语音服务
curl -s http://127.0.0.1:6120/healthz | python3 -m json.tool

# 桥的虚拟设备
sudo docker exec napcat sh -c 'PULSE_SERVER=unix:/app/qq-call/bridge/runtime/pulse/native pactl list short sinks'

# 日志
journalctl -u kovi-bot -f | grep qq_call
```

常见问题：

- **打进来没人接**：桥的 `phase` 没到 `connected`，或 `qq_call.enabled` 为 false。
- **接了但没声音**：`parec`/`pacat` 起不来（Pulse cookie 不对、设备名不对）；日志里
  会有 `无法启动采集` 或 `无法播放合成音频`。
- **她听到自己**：桥把 speaker 和 mic 接串了；正常时 `maibot_qq_speaker.monitor`
  只有对端声音。
- **回复很慢**：先看语音服务 `/healthz` 与 `--say` 的 RTF；ZipVoice 参考音过长是
  最常见原因。
- **电话里她开始发 QQ 消息**：检查电话端口是否被改成了 `KoviPort`；正常实现只收集
  `Outbound::Text`，不碰 OneBot。

## 已知边界

- 只有「对方打进来」；主动外呼（`#打给我`）没有重建，需要时再加桥的 `dial` 端点。
- 通话回合与私聊共用 `private:<QQ>` 会话锁：同一时间只跑一个回合。正在聊天时打进来，
  电话回合会跳过当轮（日志 `电话回合跳过`）。
- 通话内容会作为普通消息写进 surf 的私聊历史；这是刻意的（挂断后她记得这通电话），
  但它不是「语音消息」，聊天窗口里不会出现语音条。
