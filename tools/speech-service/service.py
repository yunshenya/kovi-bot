#!/usr/bin/env python3
"""芸汐的本机语音服务：中文语音识别（ASR）+ 中文语音合成（TTS）。

只监听回环地址，只被同一台机器上的 kovi-bot 调用。协议保持向后兼容：

    GET  /healthz      -> {"ok": true, "asr": ..., "tts": ..., "tts_sample_rate": ...}
    POST /v1/asr       <- audio/wav（单声道 16 位 PCM）
                       -> {"text": "..."}
    POST /v1/asr/preview <- audio/wav（0.3~4 秒，用于打断门控的滑动预览）
                       -> {"text": "..."}
    POST /v1/tts       <- {"text": "...", "sample_rate": 24000, "speed": 1.0}
                       -> 单声道 S16LE 裸 PCM，边合成边下发
                          响应头 X-Sample-Rate 给出实际采样率

这一版相比最初那版多了三件事：

* **四种后端**：VITS / Matcha / Kokoro / ZipVoice。ZipVoice 是零样本克隆，
  给一段 5~15 秒参考音 + 逐字文本，就能用任意音色说话。
* **真正边合成边下发**：sherpa-onnx 的 ``generate`` 有回调，以前逐句等整句
  生成完才写响应，首字延迟等于整句合成时间；现在按生成块直接写。
* **停顿像人**：先按句末标点切，再按逗号切；句末与逗号后的静音长度不同，
  避免所有停顿一样长。

模型加载失败时 ``/healthz`` 返回 503，并在 ``error`` 里给出原因。
"""

from __future__ import annotations

import argparse
import base64
import http.client
import io
import json
import logging
import re
import sys
import threading
import time
import urllib.error
import urllib.request
import uuid
import wave
from urllib.parse import urlparse
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

try:
    import numpy as np
except ImportError:  # pragma: no cover - 部署前由 requirements.txt 保证
    print("缺少 numpy：请先运行 pip install -r requirements.txt", file=sys.stderr)
    raise SystemExit(1)

LOGGER = logging.getLogger("speech-service")

# 请求体上限：一小时 16 kHz 单声道 S16LE 也只有 115 MB，这里取 16 MB，
# 足够 8 分钟连续语音，同时挡住畸形请求。
MAX_BODY_BYTES = 16 * 1024 * 1024
# 合成请求的最大字数。
MAX_TTS_CHARS = 800
# 打断预览音频的长度窗口：太短识别不出字，太长会把整段重识别一遍。
PREVIEW_MIN_SECONDS = 0.3
PREVIEW_MAX_SECONDS = 4.0
# 允许监听的主机：只接受回环。
LOOPBACK_HOSTS = {"127.0.0.1", "::1", "localhost"}

# 句末标点（切完之后保留标点）。
SENTENCE_END = re.compile(r"(?<=[。！？!?…；;\n])")
# 句内停顿：逗号、顿号、冒号。
CLAUSE_END = re.compile(r"(?<=[，,、：:])")

# 合成回调往客户端写块失败时，用这个异常让生成停下来。
class ClientGone(Exception):
    """客户端断开了；回调返回非 0 让 sherpa-onnx 停止生成。"""


def split_sentences(text: str) -> list[str]:
    return [part.strip() for part in SENTENCE_END.split(text) if part.strip()]


def split_clauses(sentence: str) -> list[str]:
    text = sentence.strip()
    if not text:
        return []
    clauses = [part.strip() for part in CLAUSE_END.split(text) if part.strip()]
    return clauses or [text]


def split_for_tts(text: str, quality: bool = False) -> list[tuple[str, str]]:
    """把一段话切成 ``(片段, 停顿类型)``。

    停顿类型只有两种：``sentence``（句末，停得长一点）与 ``clause``（逗号，
    停得短一点）。最后一段也按句末处理，收尾不会显得急。

    ``quality=True`` 时不按逗号切：整句一次生成，韵律模型能看到完整上下文，
    比逐逗号拼起来自然；语音消息不赶时间，值得这一次整句的等待。
    """
    chunks: list[tuple[str, str]] = []
    for sentence in split_sentences(text):
        if quality:
            chunks.append((sentence, "sentence"))
            continue
        clauses = split_clauses(sentence)
        for index, clause in enumerate(clauses):
            last = index == len(clauses) - 1
            chunks.append((clause, "sentence" if last else "clause"))
    return chunks


# --- 模型发现 ---------------------------------------------------------------


class ModelFiles:
    """从模型目录里发现 sherpa-onnx 需要的文件。"""

    @staticmethod
    def asr(directory: str) -> dict:
        root = Path(directory).expanduser()
        if not root.is_dir():
            raise FileNotFoundError(f"识别模型目录不存在: {root}")
        model = ModelFiles._first(root, ("model.int8.onnx", "model.onnx", "model.onnx.int8"))
        if model is None:
            raise FileNotFoundError(f"{root} 下没有 model.onnx 或 model.int8.onnx")
        tokens = root / "tokens.txt"
        if not tokens.is_file():
            raise FileNotFoundError(f"{root} 下没有 tokens.txt")
        return {"model": str(model), "tokens": str(tokens), "dir": str(root)}

    @staticmethod
    def tts(directory: str, kind: str, vocoder: str) -> dict:
        root = Path(directory).expanduser()
        if not root.is_dir():
            raise FileNotFoundError(f"合成模型目录不存在: {root}")
        files: dict = {"dir": str(root), "kind": kind}
        tokens = ModelFiles._require(root, "tokens.txt", "tokens.txt")
        files["tokens"] = str(tokens)
        dict_dir = root / "dict"
        files["dict_dir"] = str(dict_dir) if dict_dir.is_dir() and any(dict_dir.iterdir()) else ""
        # phone/date/number/new_heteronym 等文本正则：数字、日期、多音字靠它们
        # 才读得对，缺了会逐字念。
        files["rule_fsts"] = ",".join(sorted(str(path) for path in root.glob("*.fst")))

        if kind == "vits":
            files["model"] = str(
                ModelFiles._require(root, ("model.onnx", "model.int8.onnx"), "VITS 模型")
            )
            files["lexicon"] = str(ModelFiles._require(root, "lexicon.txt", "lexicon.txt"))
        elif kind == "matcha":
            files["acoustic_model"] = str(
                ModelFiles._require(
                    root, ("model-steps-3.onnx", "model.onnx"), "matcha 声学模型"
                )
            )
            files["vocoder"] = ModelFiles._vocoder(root, vocoder)
            files["lexicon"] = str(ModelFiles._require(root, "lexicon.txt", "lexicon.txt"))
        elif kind == "kokoro":
            files["model"] = str(
                ModelFiles._require(root, ("model.onnx", "model.int8.onnx"), "Kokoro 模型")
            )
            files["voices"] = str(ModelFiles._require(root, "voices.bin", "voices.bin"))
            lexicon = ModelFiles._first(root, ("lexicon-zh.txt", "lexicon.txt"))
            files["lexicon"] = str(lexicon) if lexicon else ""
            data_dir = root / "espeak-ng-data"
            if not data_dir.is_dir():
                raise FileNotFoundError(f"{root} 下没有 espeak-ng-data")
            files["data_dir"] = str(data_dir)
        elif kind == "zipvoice":
            files["encoder"] = str(
                ModelFiles._require(root, ("encoder.int8.onnx", "encoder.onnx"), "ZipVoice encoder")
            )
            files["decoder"] = str(
                ModelFiles._require(root, ("decoder.int8.onnx", "decoder.onnx"), "ZipVoice decoder")
            )
            files["vocoder"] = ModelFiles._vocoder(root, vocoder)
            files["lexicon"] = str(ModelFiles._require(root, "lexicon.txt", "lexicon.txt"))
            data_dir = root / "espeak-ng-data"
            files["data_dir"] = str(data_dir) if data_dir.is_dir() else ""
        else:  # pragma: no cover - argparse 已经限制取值
            raise ValueError(f"不支持的合成模型类型: {kind}")
        return files

    @staticmethod
    def _vocoder(root: Path, explicit: str) -> str:
        if explicit.strip():
            path = Path(explicit).expanduser()
            if not path.is_file():
                raise FileNotFoundError(f"声码器文件不存在: {path}")
            return str(path)
        found = ModelFiles._first(
            root,
            ("vocos_24khz.onnx", "vocos-22khz-univ.onnx", "vocoder.onnx", "hifigan_v2.onnx"),
        )
        if found is None:
            raise FileNotFoundError(
                f"{root} 下没有声码器；请用 --tts-vocoder 指定 vocos_24khz.onnx 一类的文件"
            )
        return str(found)

    @staticmethod
    def _first(root: Path, names: tuple[str, ...]) -> Path | None:
        for name in names:
            candidate = root / name
            if candidate.is_file():
                return candidate
        return None

    @staticmethod
    def _require(root: Path, names: tuple[str, ...] | str, label: str) -> Path:
        if isinstance(names, str):
            names = (names,)
        found = ModelFiles._first(root, names)
        if found is None:
            raise FileNotFoundError(f"{root} 下缺少 {label}")
        return found


def load_reference(path: str) -> tuple[list[float], int, str]:
    """读 ZipVoice 参考音：返回 (float32 样本, 采样率, 路径)。

    只接受 16 位 PCM WAV；立体声取平均。参考音会被 sherpa-onnx 反复使用，
    这里一次性转成 list，避免每次合成都重新解码。
    """
    ref = Path(path).expanduser()
    if not ref.is_file():
        raise FileNotFoundError(f"参考音不存在: {ref}")
    with wave.open(str(ref), "rb") as handle:
        channels = handle.getnchannels()
        width = handle.getsampwidth()
        rate = handle.getframerate()
        frames = handle.readframes(handle.getnframes())
    if width != 2:
        raise ValueError(f"参考音只支持 16 位 PCM，收到 {width * 8} 位")
    samples = np.frombuffer(frames, dtype=np.int16).astype(np.float32) / 32768.0
    if channels > 1:
        samples = samples.reshape(-1, channels).mean(axis=1)
    if samples.size < rate // 2:
        raise ValueError("参考音太短（少于 0.5 秒）")
    return samples.tolist(), rate, str(ref)


# --- 引擎 -------------------------------------------------------------------


class SpeechEngine:
    """懒加载、可并发调用的识别与合成引擎。"""

    def __init__(self, args: argparse.Namespace) -> None:
        self.args = args
        self._asr = None
        self._tts = None
        self._asr_lock = threading.Lock()
        self._tts_lock = threading.Lock()
        self._load_error: str | None = None
        self._asr_files: dict = {}
        self._tts_files: dict = {}
        self._reference: tuple[list[float], int] | None = None
        self._seed_key = ""
        self._seed_rate = 24_000
        self._volc_key = ""
        self._volc_appid = ""
        self._vad_model = ""

    def load(self) -> None:
        vad_model = self.args.vad_model.strip()
        if vad_model and Path(vad_model).is_file():
            self._vad_model = vad_model
            LOGGER.info("加载 VAD 模型: %s", vad_model)
        elif vad_model:
            LOGGER.warning("VAD 模型不存在，/v1/vad 将不可用: %s", vad_model)
        if self.args.asr_dir.strip():
            import sherpa_onnx

            self._asr_files = ModelFiles.asr(self.args.asr_dir)
            LOGGER.info("加载识别模型: %s", self._asr_files["model"])
            self._asr = sherpa_onnx.OfflineRecognizer.from_sense_voice(
                model=self._asr_files["model"],
                tokens=self._asr_files["tokens"],
                num_threads=self.args.threads,
                use_itn=True,
                language=self.args.asr_language,
                debug=False,
            )
        else:
            LOGGER.info("未配置识别模型，只加载合成")

        if self.args.tts_kind in ("volc", "volc-stream"):
            if self.args.tts_kind == "volc" and not self.args.volc_appid.strip():
                raise ValueError("火山 TTS 需要 --volc-appid")
            key_path = Path(self.args.volc_key_file).expanduser()
            if not key_path.is_file():
                raise FileNotFoundError(f"火山 TTS 的 key 文件不存在: {key_path}")
            self._volc_key = key_path.read_text(encoding="utf-8").strip()
            self._volc_appid = self.args.volc_appid.strip()
            if len(self._volc_key) < 16:
                raise ValueError("火山 TTS 的 key 文件内容不像一个有效 key")
            LOGGER.info(
                "火山 TTS 已配置：appid=%s voice=%s cluster=%s",
                self._volc_appid,
                self.args.volc_voice,
                self.args.volc_cluster,
            )
            return

        if self.args.tts_kind == "seed-audio":
            key_path = Path(self.args.seed_api_key_file).expanduser()
            if not key_path.is_file():
                raise FileNotFoundError(f"Seed-Audio 的 key 文件不存在: {key_path}")
            self._seed_key = key_path.read_text(encoding="utf-8").strip()
            if len(self._seed_key) < 16:
                raise ValueError("Seed-Audio 的 key 文件内容不像一个有效 key")
            LOGGER.info("Seed-Audio 已配置（远端生成，不加载本地 TTS）")
            return

        self._tts_files = ModelFiles.tts(
            self.args.tts_dir, self.args.tts_kind, self.args.tts_vocoder
        )
        LOGGER.info(
            "加载合成模型: %s（kind=%s）", self._tts_files["dir"], self.args.tts_kind
        )
        common = {
            "tokens": self._tts_files["tokens"],
            "lexicon": self._tts_files.get("lexicon", ""),
            "dict_dir": self._tts_files.get("dict_dir") or None,
        }
        if self.args.tts_kind == "matcha":
            model = sherpa_onnx.OfflineTtsModelConfig(
                matcha=sherpa_onnx.OfflineTtsMatchaModelConfig(
                    acoustic_model=self._tts_files["acoustic_model"],
                    vocoder=self._tts_files["vocoder"],
                    **common,
                ),
                num_threads=self.args.threads,
                provider="cpu",
            )
        elif self.args.tts_kind == "kokoro":
            model = sherpa_onnx.OfflineTtsModelConfig(
                kokoro=sherpa_onnx.OfflineTtsKokoroModelConfig(
                    model=self._tts_files["model"],
                    voices=self._tts_files["voices"],
                    tokens=self._tts_files["tokens"],
                    lexicon=self._tts_files.get("lexicon", ""),
                    data_dir=self._tts_files["data_dir"],
                    dict_dir=self._tts_files.get("dict_dir") or None,
                ),
                num_threads=self.args.threads,
                provider="cpu",
            )
        elif self.args.tts_kind == "zipvoice":
            samples, rate, path = load_reference(self.args.tts_reference_audio)
            LOGGER.info(
                "ZipVoice 参考音: %s（%d Hz，%.1f 秒）",
                path,
                rate,
                len(samples) / max(1, rate),
            )
            self._reference = (samples, rate)
            if not self.args.tts_reference_text.strip():
                raise ValueError("ZipVoice 需要 --tts-reference-text（参考音的逐字文本）")
            model = sherpa_onnx.OfflineTtsModelConfig(
                zipvoice=sherpa_onnx.OfflineTtsZipvoiceModelConfig(
                    tokens=self._tts_files["tokens"],
                    encoder=self._tts_files["encoder"],
                    decoder=self._tts_files["decoder"],
                    vocoder=self._tts_files["vocoder"],
                    data_dir=self._tts_files.get("data_dir", ""),
                    lexicon=self._tts_files.get("lexicon", ""),
                    feat_scale=0.1,
                    t_shift=0.5,
                    target_rms=0.1,
                    guidance_scale=1.0,
                ),
                num_threads=self.args.threads,
                provider="cpu",
            )
        else:
            model = sherpa_onnx.OfflineTtsModelConfig(
                vits=sherpa_onnx.OfflineTtsVitsModelConfig(
                    model=self._tts_files["model"],
                    # 时长预测的随机噪声：默认 0.8 会让同一句话每次长度都不一样
                    # （实测同一个字 0.29s/0.32s/0.42s 乱跳）。通话要稳定，默认关掉。
                    noise_scale_w=self.args.tts_noise_scale_w,
                    **common,
                ),
                num_threads=self.args.threads,
                provider="cpu",
            )
        self._tts = sherpa_onnx.OfflineTts(
            sherpa_onnx.OfflineTtsConfig(
                model=model,
                # 我们自己按句/逗号切，这里一次只处理一段。
                max_num_sentences=1,
                rule_fsts=self._tts_files.get("rule_fsts", "") or "",
            )
        )
        LOGGER.info(
            "模型就绪：识别 %s，合成 %s（%s Hz）",
            Path(self._asr_files.get("dir", "未配置")).name,
            self.args.tts_kind,
            self._tts.sample_rate,
        )

    @property
    def ready(self) -> bool:
        """合成可用就算就绪；识别是否可用单独用 ``asr_ready`` 看。"""
        if self.args.tts_kind == "seed-audio":
            return bool(self._seed_key)
        if self.args.tts_kind == "volc":
            return bool(self._volc_key and self._volc_appid)
        if self.args.tts_kind == "volc-stream":
            return bool(self._volc_key)
        return self._tts is not None

    @property
    def asr_ready(self) -> bool:
        return self._asr is not None

    @property
    def sample_rate(self) -> int:
        if self._tts is not None:
            return int(self._tts.sample_rate)
        if self.args.tts_kind in ("seed-audio", "volc", "volc-stream"):
            return self._seed_rate
        return 0

    @property
    def load_error(self) -> str | None:
        return self._load_error

    def remember_error(self, error: BaseException) -> None:
        self._load_error = str(error)

    def transcribe(self, wav_bytes: bytes) -> str:
        with wave.open(io.BytesIO(wav_bytes), "rb") as handle:
            channels = handle.getnchannels()
            width = handle.getsampwidth()
            rate = handle.getframerate()
            frames = handle.readframes(handle.getnframes())
        if width != 2:
            raise ValueError(f"只支持 16 位 PCM，收到 {width * 8} 位")
        if channels != 1:
            raise ValueError(f"只支持单声道，收到 {channels} 声道")
        samples = np.frombuffer(frames, dtype=np.int16).astype(np.float32) / 32768.0
        if samples.size == 0:
            return ""
        if self._asr is None:
            raise ValueError("未配置识别模型")
        with self._asr_lock:
            stream = self._asr.create_stream()
            stream.accept_waveform(rate, samples)
            self._asr.decode_stream(stream)
            return str(stream.result.text).strip()

    def vad_ready(self) -> bool:
        return bool(self._vad_model)

    def detect_speech(self, wav_bytes: bytes) -> bool:
        """整段音频里有没有人声（Silero VAD）。

        只回答「这段是不是语音」：调用方用它把噪声、咳嗽、键盘声挡在 ASR 之前。
        每次请求新建 detector——它带状态，复用会把上一段的状态带进来。
        """
        if not self._vad_model:
            raise ValueError("未配置 VAD 模型")
        with wave.open(io.BytesIO(wav_bytes), "rb") as handle:
            channels = handle.getnchannels()
            width = handle.getsampwidth()
            rate = handle.getframerate()
            frames = handle.readframes(handle.getnframes())
        if width != 2:
            raise ValueError(f"只支持 16 位 PCM，收到 {width * 8} 位")
        if channels != 1:
            raise ValueError(f"只支持单声道，收到 {channels} 声道")
        samples = np.frombuffer(frames, dtype=np.int16).astype(np.float32) / 32768.0
        if samples.size == 0:
            return False
        if rate != 16_000:
            samples = resample(samples, rate, 16_000)
        import sherpa_onnx

        config = sherpa_onnx.VadModelConfig()
        config.silero_vad.model = self._vad_model
        config.silero_vad.threshold = 0.5
        config.silero_vad.min_silence_duration = 0.25
        config.silero_vad.min_speech_duration = 0.25
        config.sample_rate = 16_000
        seconds = max(1, int(len(samples) / 16_000) + 1)
        detector = sherpa_onnx.VoiceActivityDetector(
            config, buffer_size_in_seconds=seconds
        )
        detector.accept_waveform(samples)
        detected = detector.is_speech_detected
        return bool(detected() if callable(detected) else detected)

    def synthesize(
        self,
        text: str,
        speed: float,
        target_rate: int | None,
        emit,
        *,
        num_steps: int | None = None,
        quality: bool = False,
        pause_ms: int | None = None,
        clause_pause_ms: int | None = None,
    ) -> None:
        """按句/逗号合成，边生成边通过 ``emit(int16 bytes)`` 下发。

        ``emit`` 返回 False 表示客户端已断开，生成立刻停止。
        ``quality=True`` 时整句生成、步数更高、停顿更长，用于语音消息。
        """
        if self.args.tts_kind == "volc-stream":
            self._volc_stream_http(text, target_rate, emit)
            return

        if self.args.tts_kind == "volc":
            self._volc_stream(text, target_rate, emit, pause_ms, clause_pause_ms)
            return

        if self.args.tts_kind == "seed-audio":
            pcm, rate = self._seed_synthesize(text)
            if target_rate and rate != target_rate:
                audio = np.frombuffer(pcm, dtype=np.int16).astype(np.float32) / 32768.0
                audio = resample(audio, rate, target_rate)
                pcm = np.clip(audio * 32767.0, -32768.0, 32767.0).astype(np.int16).tobytes()
            emit(pcm)
            return

        speed = max(0.5, min(2.0, speed))
        steps = num_steps or self.args.tts_num_steps
        sentence_pause = self.args.pause_ms if pause_ms is None else pause_ms
        short_pause = self.args.clause_pause_ms if clause_pause_ms is None else clause_pause_ms
        # 静音也要按「实际下发」的采样率生成，否则重采样时会把停顿拉长或压短。
        pause_rate = int(target_rate or self._tts.sample_rate)
        for clause, kind in split_for_tts(text, quality):
            with self._tts_lock:
                stop = self._generate_clause(clause, speed, target_rate, emit, steps)
            if stop:
                return
            pause = sentence_pause if kind == "sentence" else short_pause
            if pause > 0 and not self._emit_silence(pause_rate, pause, emit):
                return

    def _volc_stream_http(self, text: str, target_rate: int | None, emit) -> None:
        """v3 单向流式：整段文本一次请求，NDJSON 分块返回 PCM。

        比 v1 逐段请求少一半首音（实测 0.61 秒 vs 1.0 秒），也不会在句间
        拼出接缝。请求失败且还没播任何音频时，整段回退本地 6120。
        """
        body = json.dumps(
            {
                "req_params": {
                    "text": text,
                    "speaker": self.args.volc_voice,
                    "audio_params": {
                        "format": "pcm",
                        "speech_rate": self.args.volc_speech_rate,
                    },
                }
            },
            ensure_ascii=False,
        ).encode("utf-8")
        headers = {
            "Content-Type": "application/json",
            "X-Api-Key": self._volc_key,
            "X-Api-Resource-Id": self.args.volc_resource_id,
            "X-Api-Request-Id": str(uuid.uuid4()),
        }
        endpoint = urlparse(self.args.volc_stream_endpoint)
        connection = http.client.HTTPSConnection(
            endpoint.hostname or "openspeech.bytedance.com",
            timeout=self.args.volc_timeout_secs,
        )
        path = endpoint.path or "/api/v3/tts/unidirectional"
        started = time.monotonic()
        first_audio = None
        leading = True
        emitted = False
        try:
            connection.request("POST", path, body=body, headers=headers)
            response = connection.getresponse()
            if response.status != 200:
                detail = response.read().decode("utf-8", "replace")[:200]
                raise RuntimeError(f"火山流式 HTTP {response.status}: {detail}")
            while True:
                line = response.readline()
                if not line:
                    break
                line = line.strip()
                if not line:
                    continue
                payload = json.loads(line)
                code = int(payload.get("code") or 0)
                if code == 20000000:
                    break
                if code != 0:
                    raise RuntimeError(
                        f"火山流式返回 {code}: {payload.get('message')}"
                    )
                encoded = payload.get("data")
                if not encoded:
                    continue
                pcm = base64.b64decode(encoded)
                if leading and pcm:
                    first = next(
                        (index for index, byte in enumerate(pcm) if byte != 0), len(pcm)
                    )
                    pcm = pcm[first:]
                    if pcm:
                        leading = False
                if not pcm:
                    continue
                if first_audio is None:
                    first_audio = time.monotonic() - started
                    LOGGER.info("火山流式首块: %.2f 秒", first_audio)
                if target_rate and target_rate != self._seed_rate:
                    audio = np.frombuffer(pcm, dtype=np.int16).astype(np.float32) / 32768.0
                    audio = resample(audio, self._seed_rate, target_rate)
                    pcm = np.clip(audio * 32767.0, -32768.0, 32767.0).astype(np.int16).tobytes()
                if not emit(pcm):
                    return
                emitted = True
        except Exception as error:  # noqa: BLE001 - 回退是刻意设计
            if emitted:
                LOGGER.warning("火山流式中断，保留已播部分: %s", error)
                return
            LOGGER.warning("火山流式失败，回退本地: %s", error)
            pcm, rate = self._local_fetch(text)
            if target_rate and rate != target_rate:
                audio = np.frombuffer(pcm, dtype=np.int16).astype(np.float32) / 32768.0
                audio = resample(audio, rate, target_rate)
                pcm = np.clip(audio * 32767.0, -32768.0, 32767.0).astype(np.int16).tobytes()
            emit(pcm)
            return
        finally:
            connection.close()
        if not emitted:
            raise RuntimeError("火山流式没有返回音频")
        LOGGER.info("火山流式完成: 耗时 %.2f 秒", time.monotonic() - started)

    def _volc_stream(
        self,
        text: str,
        target_rate: int | None,
        emit,
        pause_ms: int | None,
        clause_pause_ms: int | None,
    ) -> None:
        """逐逗号请求火山，失败的那一段回退本地 6120。

        通话要首块快，所以按逗号切；每段火山失败只回退这一段，不重复已经播出的内容。
        """
        sentence_pause = self.args.pause_ms if pause_ms is None else pause_ms
        short_pause = self.args.clause_pause_ms if clause_pause_ms is None else clause_pause_ms
        pause_rate = int(target_rate or self._seed_rate)
        for clause, kind in split_for_tts(text, quality=False):
            try:
                pcm, rate = self._volc_synthesize(clause)
            except Exception as error:  # noqa: BLE001 - 回退是刻意设计
                LOGGER.warning("火山合成失败，回退本地: %s", error)
                pcm, rate = self._local_fetch(clause)
            if target_rate and rate != target_rate:
                audio = np.frombuffer(pcm, dtype=np.int16).astype(np.float32) / 32768.0
                audio = resample(audio, rate, target_rate)
                pcm = np.clip(audio * 32767.0, -32768.0, 32767.0).astype(np.int16).tobytes()
            if pcm and not emit(pcm):
                return
            pause = sentence_pause if kind == "sentence" else short_pause
            if pause > 0 and not self._emit_silence(pause_rate, pause, emit):
                return

    def _volc_synthesize(self, text: str) -> tuple[bytes, int]:
        import soundfile

        body = json.dumps(
            {
                "app": {
                    "appid": self._volc_appid,
                    "token": self._volc_key,
                    "cluster": self.args.volc_cluster,
                },
                "user": {"uid": "kovi-bot"},
                "audio": {
                    "voice_type": self.args.volc_voice,
                    "encoding": "wav",
                    "sample_rate": self._seed_rate,
                    "speed_ratio": 1.0,
                },
                "request": {
                    "reqid": str(uuid.uuid4()),
                    "text": text,
                    "operation": "query",
                },
            },
            ensure_ascii=False,
        ).encode("utf-8")
        request = urllib.request.Request(
            self.args.volc_endpoint,
            data=body,
            headers={
                "Content-Type": "application/json",
                "X-Api-Key": self._volc_key,
            },
            method="POST",
        )
        started = time.monotonic()
        try:
            with urllib.request.urlopen(request, timeout=self.args.volc_timeout_secs) as response:
                payload = json.loads(response.read().decode("utf-8"))
        except urllib.error.HTTPError as error:
            detail = error.read().decode("utf-8", "replace")[:200]
            raise RuntimeError(f"火山 TTS HTTP {error.code}: {detail}") from error
        except urllib.error.URLError as error:
            raise RuntimeError(f"火山 TTS 连接失败: {error.reason}") from error
        if int(payload.get("code") or 0) != 3000:
            raise RuntimeError(
                f"火山 TTS 返回 {payload.get('code')}: {payload.get('message')}"
            )
        encoded = payload.get("data")
        if not encoded:
            raise RuntimeError("火山 TTS 没有返回音频")
        audio, rate = soundfile.read(io.BytesIO(base64.b64decode(encoded)), dtype="float32")
        if audio.ndim > 1:
            audio = audio.mean(axis=1)
        if audio.size == 0:
            raise RuntimeError("火山 TTS 返回了空音频")
        pcm = np.clip(audio * 32767.0, -32768.0, 32767.0).astype(np.int16).tobytes()
        LOGGER.info(
            "火山合成完成: %.1f 秒, %d Hz, 耗时 %.2f 秒",
            audio.size / max(1, rate),
            rate,
            time.monotonic() - started,
        )
        return pcm, int(rate)

    def _local_fetch(self, text: str) -> tuple[bytes, int]:
        body = json.dumps(
            {"text": text, "sample_rate": self._seed_rate}, ensure_ascii=False
        ).encode("utf-8")
        request = urllib.request.Request(
            self.args.volc_fallback_url,
            data=body,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(request, timeout=self.args.volc_timeout_secs) as response:
            rate = int(response.headers.get("X-Sample-Rate") or self._seed_rate)
            pcm = response.read()
        return pcm, rate

    def _seed_synthesize(self, text: str) -> tuple[bytes, int]:
        """调用 Seed-Audio 生成整段语音；返回 (S16LE PCM, 采样率)。

        一次请求生成整条消息，而不是逐句拼：Seed-Audio 是场景生成模型，分段
        调用会让音色和底噪在不同句之间漂移。
        """
        if not self._seed_key:
            raise RuntimeError("Seed-Audio 未配置 key")
        prompt = f"{self.args.seed_voice_prompt}“{text.strip()}”"
        body = json.dumps(
            {
                "model": "seed-audio-1.0",
                "text_prompt": prompt,
                "audio_config": {
                    "format": "mp3",
                    "sample_rate": self._seed_rate,
                    "pitch_rate": 0,
                    "speech_rate": 0,
                    "loudness_rate": 0,
                },
                "watermark": {},
            },
            ensure_ascii=False,
        ).encode("utf-8")
        request = urllib.request.Request(
            self.args.seed_endpoint,
            data=body,
            headers={
                "Content-Type": "application/json",
                "X-Api-Key": self._seed_key,
            },
            method="POST",
        )
        started = time.monotonic()
        try:
            with urllib.request.urlopen(request, timeout=self.args.seed_timeout_secs) as response:
                payload = json.loads(response.read().decode("utf-8"))
        except urllib.error.HTTPError as error:
            detail = error.read().decode("utf-8", "replace")[:300]
            raise RuntimeError(f"Seed-Audio HTTP {error.code}: {detail}") from error
        except urllib.error.URLError as error:
            raise RuntimeError(f"Seed-Audio 连接失败: {error.reason}") from error
        encoded = payload.get("audio")
        if not encoded:
            raise RuntimeError(f"Seed-Audio 没有返回音频: {str(payload)[:300]}")
        mp3 = base64.b64decode(encoded)
        import soundfile  # 只在 Seed-Audio 模式需要

        audio, rate = soundfile.read(io.BytesIO(mp3), dtype="float32")
        if audio.ndim > 1:
            audio = audio.mean(axis=1)
        if audio.size == 0:
            raise RuntimeError("Seed-Audio 返回了空音频")
        pcm = np.clip(audio * 32767.0, -32768.0, 32767.0).astype(np.int16).tobytes()
        LOGGER.info(
            "Seed-Audio 生成完成: %.1f 秒, %d Hz, 耗时 %.1f 秒",
            audio.size / max(1, rate),
            rate,
            time.monotonic() - started,
        )
        return pcm, int(rate)

    def _generate_clause(
        self,
        clause: str,
        speed: float,
        target_rate: int | None,
        emit,
        num_steps: int,
    ) -> bool:
        """合成一段；返回 True 表示客户端断开、应停止整个响应。"""
        state = {"gone": False}

        def on_chunk(samples, _progress) -> int:
            try:
                block = self._to_pcm(samples, target_rate)
                if block and not emit(block):
                    state["gone"] = True
                    return 1
            except (BrokenPipeError, ConnectionResetError):
                state["gone"] = True
                return 1
            return 0

        if self.args.tts_kind == "zipvoice":
            assert self._reference is not None
            prompt_samples, prompt_rate = self._reference
            self._tts.generate(
                clause,
                self.args.tts_reference_text,
                prompt_samples,
                prompt_rate,
                speed,
                num_steps,
                callback=on_chunk,
            )
        else:
            self._tts.generate(
                clause,
                sid=self.args.tts_speaker,
                speed=speed,
                callback=on_chunk,
            )
        return state["gone"]

    def _to_pcm(self, samples, target_rate: int | None) -> bytes:
        audio = np.asarray(samples, dtype=np.float32)
        if audio.size == 0:
            return b""
        rate = int(self._tts.sample_rate)
        if target_rate and rate != target_rate:
            audio = resample(audio, rate, target_rate)
        return np.clip(audio * 32767.0, -32768.0, 32767.0).astype(np.int16).tobytes()

    def _emit_silence(self, rate: int, pause_ms: int, emit) -> bool:
        samples = max(1, int(rate * pause_ms / 1000))
        return emit(b"\x00\x00" * samples)


def wav_seconds(wav_bytes: bytes) -> float:
    """WAV 的时长（秒）。只解析头，不读采样。"""
    with wave.open(io.BytesIO(wav_bytes), "rb") as handle:
        rate = handle.getframerate()
        frames = handle.getnframes()
    return frames / rate if rate else 0.0


def resample(samples: "np.ndarray", source_rate: int, target_rate: int) -> "np.ndarray":
    """线性插值重采样。只在调用方明确指定了和模型不同的采样率时才会走到。"""
    if source_rate == target_rate or samples.size == 0:
        return samples
    duration = samples.size / float(source_rate)
    target_count = max(1, int(round(duration * target_rate)))
    source_positions = np.linspace(0.0, duration, num=samples.size, endpoint=False)
    target_positions = np.linspace(0.0, duration, num=target_count, endpoint=False)
    return np.interp(target_positions, source_positions, samples).astype(np.float32)


# --- HTTP -------------------------------------------------------------------


class Handler(BaseHTTPRequestHandler):
    server_version = "YunxiSpeech/2.0"
    # 流式响应没有 Content-Length，用 HTTP/1.0 的「连接关闭即结束」语义。
    protocol_version = "HTTP/1.0"

    engine: SpeechEngine

    def log_message(self, fmt: str, *args) -> None:  # noqa: A003 - 基类签名
        LOGGER.debug("%s - %s", self.address_string(), fmt % args)

    def _send_json(self, status: HTTPStatus, payload: dict) -> None:
        body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _error(self, status: HTTPStatus, message: str) -> None:
        self._send_json(status, {"ok": False, "error": message})

    def do_GET(self) -> None:  # noqa: N802 - 基类约定
        if self.path.split("?")[0] != "/healthz":
            self._error(HTTPStatus.NOT_FOUND, "not found")
            return
        engine = self.engine
        ok = engine.ready
        payload = {
            "ok": ok,
            "asr": engine.asr_ready,
            "tts": engine.ready,
            "tts_sample_rate": engine.sample_rate,
            "vad": engine.vad_ready,
            "tts_kind": engine.args.tts_kind,
            "tts_speaker": engine.args.tts_speaker,
        }
        if not ok:
            payload["error"] = engine.load_error or "模型未就绪"
            self._send_json(HTTPStatus.SERVICE_UNAVAILABLE, payload)
            return
        self._send_json(HTTPStatus.OK, payload)

    def do_POST(self) -> None:  # noqa: N802 - 基类约定
        path = self.path.split("?")[0]
        try:
            if path == "/v1/asr":
                self._handle_asr()
            elif path == "/v1/asr/preview":
                self._handle_asr(preview=True)
            elif path == "/v1/vad":
                self._handle_vad()
            elif path == "/v1/tts":
                self._handle_tts()
            else:
                self._error(HTTPStatus.NOT_FOUND, "not found")
        except ValueError as error:
            self._error(HTTPStatus.BAD_REQUEST, str(error))
        except Exception as error:  # noqa: BLE001 - 顶层边界，必须回一个 JSON
            LOGGER.exception("请求处理失败: %s", error)
            try:
                self._error(HTTPStatus.INTERNAL_SERVER_ERROR, str(error))
            except (BrokenPipeError, ConnectionResetError):
                pass

    def _read_body(self) -> bytes:
        length = int(self.headers.get("Content-Length") or 0)
        if length <= 0:
            raise ValueError("请求体为空")
        if length > MAX_BODY_BYTES:
            raise ValueError("请求体过大")
        body = self.rfile.read(length)
        if len(body) != length:
            raise ValueError("请求体不完整")
        return body

    def _handle_asr(self, preview: bool = False) -> None:
        body = self._read_body()
        if preview:
            seconds = wav_seconds(body)
            if seconds < PREVIEW_MIN_SECONDS:
                # 太短的一段音频（刚开口）没有识别价值，直接回空，
                # 让调用方继续等硬打断条件。
                self._send_json(HTTPStatus.OK, {"text": ""})
                return
            if seconds > PREVIEW_MAX_SECONDS:
                raise ValueError(f"预览音频不能超过 {PREVIEW_MAX_SECONDS:.0f} 秒")
        text = self.engine.transcribe(body)
        self._send_json(HTTPStatus.OK, {"text": text})

    def _handle_vad(self) -> None:
        body = self._read_body()
        self._send_json(HTTPStatus.OK, {"speech": self.engine.detect_speech(body)})

    def _handle_tts(self) -> None:
        body = self._read_body()
        payload = json.loads(body.decode("utf-8"))
        text = str(payload.get("text") or "").strip()
        if not text:
            raise ValueError("text 不能为空")
        if len(text) > MAX_TTS_CHARS:
            raise ValueError(f"text 超过 {MAX_TTS_CHARS} 字")
        speed = float(payload.get("speed") or self.engine.args.tts_speed)
        target_rate = payload.get("sample_rate")
        target_rate = int(target_rate) if target_rate else None
        if target_rate is not None and not (8_000 <= target_rate <= 48_000):
            raise ValueError("sample_rate 必须在 8000 到 48000 之间")
        num_steps = payload.get("num_steps")
        num_steps = int(num_steps) if num_steps else None
        if num_steps is not None and not (1 <= num_steps <= 16):
            raise ValueError("num_steps 必须在 1 到 16 之间")
        quality = bool(payload.get("quality"))
        pause_ms = payload.get("pause_ms")
        pause_ms = int(pause_ms) if pause_ms is not None else None
        if pause_ms is not None and not (0 <= pause_ms <= 1_000):
            raise ValueError("pause_ms 必须在 0 到 1000 之间")
        clause_pause_ms = payload.get("clause_pause_ms")
        clause_pause_ms = int(clause_pause_ms) if clause_pause_ms is not None else None
        if clause_pause_ms is not None and not (0 <= clause_pause_ms <= 1_000):
            raise ValueError("clause_pause_ms 必须在 0 到 1000 之间")

        self.send_response(HTTPStatus.OK)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("X-Sample-Rate", str(target_rate or self.engine.sample_rate))
        self.end_headers()

        def emit(block: bytes) -> bool:
            try:
                self.wfile.write(block)
                return True
            except (BrokenPipeError, ConnectionResetError):
                return False

        try:
            self.engine.synthesize(
                text,
                speed,
                target_rate,
                emit,
                num_steps=num_steps,
                quality=quality,
                pause_ms=pause_ms,
                clause_pause_ms=clause_pause_ms,
            )
        except (BrokenPipeError, ConnectionResetError):
            LOGGER.debug("客户端提前断开，合成停止")
        except Exception as error:  # noqa: BLE001 - 响应头已发出，只能记日志
            LOGGER.exception("合成失败: %s", error)


# --- 入口 -------------------------------------------------------------------


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="芸汐本机语音服务（ASR + TTS）")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=6120)
    parser.add_argument("--threads", type=int, default=2, help="ONNX Runtime 线程数")
    parser.add_argument("--asr-dir", default="", help="SenseVoice 模型目录；只测 TTS 时可省略")
    parser.add_argument("--vad-model", default="", help="Silero VAD ONNX 模型；配了才提供 /v1/vad")
    parser.add_argument("--asr-language", default="zh", help="识别语言（auto/zh/en/ja/ko/yue）")
    parser.add_argument(
        "--tts-kind",
        default="vits",
        choices=["vits", "matcha", "kokoro", "zipvoice", "seed-audio", "volc", "volc-stream"],
    )
    parser.add_argument("--tts-dir", default="", help="合成模型目录（seed-audio 不需要）")
    # Seed-Audio 1.0：云端场景音频生成，只用于语音消息（生成一次要 10~30 秒）。
    # 火山引擎「豆包语音合成 2.0」：新版控制台用 X-Api-Key 鉴权。
    parser.add_argument("--volc-appid", default="", help="语音应用 APP ID")
    parser.add_argument(
        "--volc-key-file", default="", help="X-Api-Key 文件（0600，内容是一行 key）"
    )
    parser.add_argument("--volc-cluster", default="volcano_tts")
    parser.add_argument(
        "--volc-voice", default="zh_female_wenrouxiaoya_uranus_bigtts"
    )
    parser.add_argument(
        "--volc-endpoint", default="https://openspeech.bytedance.com/api/v1/tts"
    )
    parser.add_argument(
        "--volc-fallback-url",
        default="http://127.0.0.1:6120/v1/tts",
        help="火山失败时回退的本地 TTS 地址",
    )
    parser.add_argument("--volc-timeout-secs", type=int, default=20)
    # v3 单向流式：NDJSON 分块返回，首块约 0.5~0.7 秒。
    parser.add_argument(
        "--volc-stream-endpoint",
        default="https://openspeech.bytedance.com/api/v3/tts/unidirectional",
    )
    parser.add_argument("--volc-resource-id", default="seed-tts-2.0")
    parser.add_argument(
        "--volc-speech-rate",
        type=int,
        default=0,
        help="火山语速 -50~100；电话用 20 让节奏更连贯",
    )
    parser.add_argument(
        "--seed-api-key-file",
        default="",
        help="Seed-Audio 的 X-Api-Key 文件（0600，内容是一行 key）",
    )
    parser.add_argument(
        "--seed-endpoint",
        default="https://openspeech.bytedance.com/api/v3/tts/create",
    )
    parser.add_argument(
        "--seed-voice-prompt",
        default="安静室内，只保留人声，不要背景音乐和音效。一位温柔亲和的年轻女声，用自然口语轻声说：",
    )
    parser.add_argument("--seed-timeout-secs", type=int, default=180)
    parser.add_argument("--tts-vocoder", default="", help="声码器文件（matcha/zipvoice）")
    parser.add_argument("--tts-speaker", type=int, default=0)
    parser.add_argument("--tts-speed", type=float, default=1.0)
    parser.add_argument("--tts-noise-scale-w", type=float, default=0.0)
    parser.add_argument("--tts-num-steps", type=int, default=4, help="ZipVoice 生成步数")
    parser.add_argument("--tts-reference-audio", default="", help="ZipVoice 参考音 WAV")
    parser.add_argument("--tts-reference-text", default="", help="参考音的逐字文本")
    parser.add_argument(
        "--tts-reference-text-file", default="", help="从文件读参考音文本（优先于 --tts-reference-text）"
    )
    parser.add_argument("--pause-ms", type=int, default=180, help="句末停顿")
    parser.add_argument("--clause-pause-ms", type=int, default=80, help="逗号后停顿")
    parser.add_argument("--check", action="store_true", help="只加载模型并打印 health 后退出")
    parser.add_argument("--say", default="", help="合成一句话到 --out（用于试听/基准）")
    parser.add_argument("--quality", action="store_true", help="--say 用语音消息的高质量模式")
    parser.add_argument("--out", default="", help="--say 的输出 WAV 路径")
    return parser


def write_wav(path: str, pcm: bytes, rate: int) -> None:
    with wave.open(path, "wb") as handle:
        handle.setnchannels(1)
        handle.setsampwidth(2)
        handle.setframerate(rate)
        handle.writeframes(pcm)


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    logging.basicConfig(
        level=logging.INFO,
        format="%(asctime)s %(levelname)-5s %(message)s",
    )
    if args.host not in LOOPBACK_HOSTS:
        print(f"拒绝监听非回环地址: {args.host}", file=sys.stderr)
        return 2
    if args.tts_kind == "zipvoice":
        if not args.tts_reference_audio.strip():
            print("ZipVoice 需要 --tts-reference-audio", file=sys.stderr)
            return 2
        if args.tts_reference_text_file.strip():
            args.tts_reference_text = Path(args.tts_reference_text_file).read_text(
                encoding="utf-8"
            ).strip()
        if not args.tts_reference_text.strip():
            print("ZipVoice 需要 --tts-reference-text 或 --tts-reference-text-file", file=sys.stderr)
            return 2

    engine = SpeechEngine(args)
    try:
        engine.load()
    except Exception as error:  # noqa: BLE001 - 启动失败要把原因留给运维
        engine.remember_error(error)
        print(f"模型加载失败: {error}", file=sys.stderr)
        return 1

    if args.say:
        if not args.out.strip():
            print("--say 需要 --out", file=sys.stderr)
            return 2
        chunks: list[bytes] = []
        started = time.monotonic()
        engine.synthesize(
            args.say,
            args.tts_speed,
            None,
            lambda block: chunks.append(block) or True,
            num_steps=args.tts_num_steps,
            quality=args.quality,
        )
        pcm = b"".join(chunks)
        elapsed = time.monotonic() - started
        write_wav(args.out, pcm, engine.sample_rate)
        seconds = len(pcm) / 2 / max(1, engine.sample_rate)
        print(
            json.dumps(
                {
                    "out": args.out,
                    "seconds": round(seconds, 2),
                    "elapsed": round(elapsed, 3),
                    "rtf": round(elapsed / seconds, 3) if seconds > 0 else None,
                },
                ensure_ascii=False,
            )
        )
        return 0

    if args.check:
        print(
            json.dumps(
                {
                    "ok": engine.ready,
                    "tts_kind": args.tts_kind,
                    "tts_sample_rate": engine.sample_rate,
                },
                ensure_ascii=False,
            )
        )
        return 0

    Handler.engine = engine
    server = ThreadingHTTPServer((args.host, args.port), Handler)
    LOGGER.info("语音服务监听 http://%s:%d", args.host, args.port)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
