#!/usr/bin/env bash
# 下载本机语音服务需要的模型。
#
# 用法：
#   tools/speech-service/download-models.sh [--dir DIR] [--backend vits|matcha|kokoro|zipvoice]...
#
# 默认下载 ASR（SenseVoice int8）+ VITS。ZipVoice 还需要 vocos_24khz 声码器；
# Matcha/Kokoro 的依赖也在这里一起下。
set -euo pipefail

dir="${SPEECH_MODELS_DIR:-$HOME/.local/share/yunxi-speech/models}"
backends=()

while [ "$#" -gt 0 ]; do
    case "$1" in
        --dir) dir="$2"; shift 2 ;;
        --backend) backends+=("$2"); shift 2 ;;
        -h|--help)
            sed -n '2,10p' "$0"
            exit 0
            ;;
        *) echo "未知参数: $1" >&2; exit 2 ;;
    esac
done

if [ "${#backends[@]}" -eq 0 ]; then
    backends=(vits)
fi

mkdir -p "$dir"
cd "$dir"

fetch() {
    local url="$1" archive="$2"
    if [ -d "${archive%.tar.bz2}" ]; then
        echo "已存在，跳过: ${archive%.tar.bz2}"
        return
    fi
    echo "下载 $archive"
    curl -fL --retry 3 --retry-delay 2 -o "$archive" "$url"
    tar xf "$archive"
    rm -f "$archive"
}

asr="sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17"
if [ ! -d "$asr" ]; then
    fetch "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/$asr.tar.bz2" "$asr.tar.bz2"
fi

base="https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models"
vocoder_base="https://github.com/k2-fsa/sherpa-onnx/releases/download/vocoder-models"

for backend in "${backends[@]}"; do
    case "$backend" in
        vits)
            fetch "$base/sherpa-onnx-vits-zh-ll.tar.bz2" sherpa-onnx-vits-zh-ll.tar.bz2
            ;;
        matcha)
            fetch "$base/matcha-icefall-zh-baker.tar.bz2" matcha-icefall-zh-baker.tar.bz2
            if [ ! -f vocos-22khz-univ.onnx ]; then
                curl -fL --retry 3 -o vocos-22khz-univ.onnx "$vocoder_base/vocos-22khz-univ.onnx"
            fi
            ;;
        kokoro)
            fetch "$base/kokoro-int8-multi-lang-v1_1.tar.bz2" kokoro-int8-multi-lang-v1_1.tar.bz2
            ;;
        zipvoice)
            fetch "$base/sherpa-onnx-zipvoice-distill-int8-zh-en-emilia.tar.bz2" \
                sherpa-onnx-zipvoice-distill-int8-zh-en-emilia.tar.bz2
            if [ ! -f vocos_24khz.onnx ]; then
                curl -fL --retry 3 -o vocos_24khz.onnx "$vocoder_base/vocos_24khz.onnx"
            fi
            ;;
        *)
            echo "未知后端: $backend" >&2
            exit 2
            ;;
    esac
done

echo "模型目录: $dir"
ls -1 "$dir"
