# 本机语音服务（ASR + TTS）

芸汐打 QQ 语音电话时，需要把对方的声音转成文字、再把她的话合成成声音。这两件事
都由这个常驻在**部署机器本机**的小服务完成，只监听 `127.0.0.1`。

## 为什么是一个独立进程

中文流式识别与合成的实际实现是 ONNX Runtime 加模型文件。把它们链接进机器人
二进制会让 CI 多出一套原生依赖和一个几十 MB 的二进制；做成独立服务则可以：

- 机器人二进制的构建流程完全不变（`cargo build --release --locked` 照旧）；
- 模型、音色、采样率想换就换，不用重新发布机器人；
- 语音引擎崩了只影响通话，不会把聊天一起带走；
- `/healthz` 能直接告诉运维「模型没加载起来」以及为什么。

## 协议

机器人只依赖下面三个端点。你自己实现一份同样的服务也可以替换掉它。

### `GET /healthz`

```json
{"ok": true, "asr": true, "tts": true, "tts_sample_rate": 24000,
 "tts_kind": "zipvoice", "tts_speaker": 0}
```

模型没加载起来时返回 `503`，并在 `error` 字段里给出原因。

### `POST /v1/asr`

- 请求体：WAV（单声道、16 位 PCM）。采样率写在 WAV 头里。
- 响应：`{"text": "识别结果"}`

### `POST /v1/asr/preview`

打断门控用的滑动预览，与 `/v1/asr` 同一个识别模型：

- 请求体：WAV，时长 0.3~4 秒（短于 0.3 秒直接返回空文本，长于 4 秒返回 400）。
- 响应：`{"text": "..."}`，只用来判断「对方是在说话，还是只嗯了一声」。
- 调用方只用它做提前打断，不把它当作最终转写；服务端不保存任何状态。

### `POST /v1/tts`

- 请求体：`{"text": "要合成的话", "sample_rate": 24000, "speed": 1.0}`
  （后两个可选）
- 响应体：单声道 S16LE 裸 PCM，**边合成边下发**
- 响应头 `X-Sample-Rate`：实际采样率。机器人以这个值为准。

服务内部先按句末标点切，再按逗号/顿号切；句末停顿 `--pause-ms`（默认 180 ms）、
逗号后 `--clause-pause-ms`（默认 80 ms）。合成调用的是 sherpa-onnx 的
`generate(callback=...)`，生成一块写一块，首字延迟不再是「整句合成时间」。

## 模型选型

| 用途 | 默认模型 | 大小 | 说明 |
|---|---|---|---|
| 识别 | `sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17` | 230 MB | 非自回归，CPU 上很快；中英日韩粤 |
| 合成 · 稳 | `sherpa-onnx-vits-zh-ll` | 119 MB | 16 kHz，5 个音色；最稳，但音色偏旧 |
| 合成 · 自然 | `matcha-icefall-zh-baker` + `vocos-22khz-univ.onnx` | 75 + 51 MB | 1 个女声，22.05 kHz；明显比 VITS 自然，**Baker 数据集仅限非商业** |
| 合成 · 好听 | `kokoro-int8-multi-lang-v1_1` | 147 MB | 24 kHz，中英混读，4 女 4 男；这台 4 核机可能跑不到实时 |
| 合成 · 克隆 | `sherpa-onnx-zipvoice-distill-int8-zh-en-emilia` + `vocos_24khz.onnx` | 109 MB + 声码器 | **零样本克隆**，给 5~15 秒参考音 + 逐字文本；当前最拟人 |

模型许可要注意：Matcha 用的 Baker 数据集、ZipVoice 用的 Emilia 语料都标注了
**仅限非商业**；自己用没问题，商用前先确认。

## 安装

```bash
# 1. 依赖（Ubuntu 24.04）
sudo apt-get install -y python3-venv

# 2. 放脚本
install -d -m 0755 ~/yunxi-speech
install -m 0755 tools/speech-service/service.py ~/yunxi-speech/service.py

# 3. 建虚拟环境并装依赖
python3 -m venv ~/yunxi-speech/.venv
~/yunxi-speech/.venv/bin/pip install -U pip
~/yunxi-speech/.venv/bin/pip install -r tools/speech-service/requirements.txt

# 4. 下模型（约 0.4~1 GB，落到 ~/.local/share/yunxi-speech/models）
SPEECH_MODELS_DIR=~/.local/share/yunxi-speech/models \
  tools/speech-service/download-models.sh --backend vits --backend zipvoice

# 5. 先跑一句试听 / 量 RTF（不启动 HTTP）
~/yunxi-speech/.venv/bin/python ~/yunxi-speech/service.py \
  --asr-dir ~/.local/share/yunxi-speech/models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17 \
  --tts-kind zipvoice \
  --tts-dir ~/.local/share/yunxi-speech/models/sherpa-onnx-zipvoice-distill-int8-zh-en-emilia \
  --tts-vocoder ~/.local/share/yunxi-speech/models/vocos_24khz.onnx \
  --tts-reference-audio ~/.local/share/yunxi-speech/reference.wav \
  --tts-reference-text-file ~/.local/share/yunxi-speech/reference.txt \
  --port 6120 \
  --say "喂，我在的，怎么啦？" --out /tmp/tts.wav

# 6. 起服务
~/yunxi-speech/.venv/bin/python ~/yunxi-speech/service.py ... --port 6120
```

### ZipVoice 的参考音

- 5~15 秒、单人、干净（无背景音乐/混响），16 位 PCM WAV；
- `--tts-reference-text-file`（或 `--tts-reference-text`）必须和音频里说的**逐字一致**，差一个字音色就会漂；
- 换参考音只改这两个参数，不用动机器人。

参考音本身决定音色上限：温柔、活泼、少女、成熟，选一段你听着舒服的就行。

### Matcha / Kokoro

```bash
# Matcha
--tts-kind matcha \
--tts-dir .../matcha-icefall-zh-baker \
--tts-vocoder .../vocos-22khz-univ.onnx

# Kokoro（--tts-speaker 0~7 是中文音色：晓北/晓妮/晓晓/晓伊、云健/云希/云夏/云扬）
--tts-kind kokoro \
--tts-dir .../kokoro-int8-multi-lang-v1_1 \
--tts-speaker 3
```

### Seed-Audio（云端，仅语音消息）

Seed-Audio 1.0 是场景音频生成模型：一次请求给整条消息，音色比本地克隆更接近真人，
但一条 5~15 秒的语音要 **10~60 秒**，只适合语音消息，不适合通话。

```bash
# key 文件只放一行，权限 0600
install -m 600 /dev/null ~/.config/yunxi/seed_audio.key
printf '%s' '你的 X-Api-Key' > ~/.config/yunxi/seed_audio.key

python service.py --tts-kind seed-audio   --seed-api-key-file ~/.config/yunxi/seed_audio.key   --host 127.0.0.1 --port 6130
```

- 服务不加载任何本地 TTS 模型，常驻约 100 MB；
- `--seed-voice-prompt` 是固定的音色描述，默认“安静室内、只保留人声、温柔亲和的年轻女声”；
- 返回 MP3 由 `soundfile` 解码成 S16LE PCM，机器人只看到 `/v1/tts` 的裸 PCM；
- 机器人侧把 `qq_voice.tts_url` 指到 `http://127.0.0.1:6130/v1/tts`，
  `tts_timeout_secs` 至少 120；`qq_call.tts_url` 保持 6120 不受影响；
- 失败时机器人会在日志里打 `语音消息生成失败: ...` 并提示改用文字，不会丢回复。

systemd 单元示例见本目录的 `yunxi-speech-seed.service`。

### 火山「豆包语音合成 2.0」（云端，电话用，带本地回退）

新版语音控制台用 **API Key** 鉴权（`X-Api-Key`），不是旧的 AppID + Access Token
Bearer 方式；集群必须是 **`volcano_tts`**（不是 `volcano_mega`，mega 会报
`Fail to load mega model`）。音色 ID 从控制台「音色库」复制。

```bash
# key 文件只放一行 API Key，权限 0600
install -m 600 /dev/null ~/.config/yunxi/volc_tts.key
printf '%s' '你的语音 API Key' > ~/.config/yunxi/volc_tts.key

python service.py --tts-kind volc   --volc-appid 4381496948   --volc-key-file ~/.config/yunxi/volc_tts.key   --volc-voice zh_female_wenrouxiaoya_uranus_bigtts   --volc-fallback-url http://127.0.0.1:6120/v1/tts   --host 127.0.0.1 --port 6140
```

- `volc-stream` 走 `/api/v3/tts/unidirectional`：整段文本一次请求，NDJSON 逐行
  返回 base64 PCM，首块实测 0.56~0.64 秒；没有句间接缝；
- 请求失败且还没播出音频时，整段回退到 6120 的本地 ZipVoice；已经播出一部分
  则保留已播内容并记日志；
- `volc` 是旧的 v1 整段 HTTP（首块约 1 秒），保留作对比与回退；
- 声线：电话用 Vivi 2.0（`zh_female_vv_uranus_bigtts`），`--volc-speech-rate 20`
  让逗号后的停顿更短；温柔小雅在长句里停顿 0.5~0.7 秒，听起来一顿一顿；
- 电话链路把 `qq_call.tts_url` 指到 `http://127.0.0.1:6140/v1/tts`，
  `qq_voice` 仍走 6130 的 Seed-Audio；
- systemd 单元示例见 `yunxi-speech-volc.service`。

## 性能与资源

4 核 / 4 GB 的机器上：

| 组件 | CPU | 内存 |
|---|---|---|
| 识别（int8，2 线程） | 通话时约 0.1 核 | 300–500 MB |
| 合成（2 线程） | 说话时约 0.3 核 | 300–400 MB |

`--threads` 默认 2，是为了给 QQ（第二个 Electron 进程）和系统留余量；调成 4 会在
最需要延迟的时候制造争抢。

`--say` 会打印 `seconds` / `elapsed` / `rtf`，换模型前先量一遍：RTF 接近或超过 1
意味着合成跟不上说话，通话会越说越滞后。

## 排查

```bash
curl -s http://127.0.0.1:6120/healthz | python3 -m json.tool

# 合成一句话，直接听
curl -s -X POST http://127.0.0.1:6120/v1/tts \
  -H 'Content-Type: application/json' \
  -d '{"text":"你好呀，我在的。"}' --output /tmp/tts.pcm
ffplay -f s16le -ar 24000 -ac 1 /tmp/tts.pcm

# 识别一句话
curl -s -X POST http://127.0.0.1:6120/v1/asr \
  -H 'Content-Type: audio/wav' --data-binary @/tmp/utt.wav
```

常见问题：

- **`/healthz` 返回 503**：看 `error` 字段，通常是模型目录写错、声码器没下、或者
  ZipVoice 的参考音/文本缺失。
- **声音变调、快放或慢放**：`X-Sample-Rate` 没有被使用；客户端要按响应头启动播放。
- **合成很慢 / 越说越滞后**：先看 `--say` 的 `rtf`；大于 1 就得换更快的模型或减线程
  争抢。
- **数字被逐字念**：模型目录里缺 `number.fst` / `date.fst`。
- **ZipVoice 音色不像参考音**：`--tts-reference-text` 和音频不一致，或参考音有音乐/混响。
