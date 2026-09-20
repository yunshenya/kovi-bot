#!/usr/bin/env bash
#
# 一键起"本地大脑"：把 llama-server 按本仓库需要的形状拉起来。
#
# 为什么需要它：宿主走的是 OpenAI 兼容的 `chat/completions`（带 tools 与 stream），
# 而**本地服务的默认参数会让它看起来"不说话"**——
# 思考模型会把 `max_tokens` 全花在 `reasoning_content` 上，可见正文是空的，
# 宿主那侧不报错、只表现为沉默。这个脚本把三个必须对齐的点固定下来：
#
#   1. `--reasoning off`：**在服务端关思考**（放在服务端而不是请求里，
#      宿主就不用改一行代码）。旧写法 `--chat-template-kwargs '{"enable_thinking":false}'`
#      在当前构建上已被弃用并会打警告；
#   2. 线程取**物理核**（不是逻辑核）；
#   3. `--parallel 1` + 明确的 ctx（QQ 场景一个人说话，多 slot 只是白占 KV）。
#
# 用法：
#   scripts/run-local-brain.sh <模型.gguf> [端口]
#   PORT=8791 CTX=4096 THREADS=6 scripts/run-local-brain.sh model.gguf
# 停止：Ctrl-C，或 `pkill -f llama-server`

set -euo pipefail

model="${1:-}"
# 第二个位置参数是端口；也允许用 PORT 环境变量覆盖。第一版只读环境变量、
# 把 `[端口]` 这件事漏了——文档写了却做不到，比不写更坏。
port="${2:-${PORT:-8791}}"
ctx="${CTX:-4096}"

if [[ -z "$model" ]]; then
    echo "用法: $0 <模型.gguf> [端口]" >&2
    exit 2
fi
if [[ ! -f "$model" ]]; then
    echo "找不到模型文件: $model" >&2
    exit 2
fi
if ! command -v llama-server >/dev/null 2>&1; then
    echo "缺少 llama-server（brew install llama.cpp）" >&2
    exit 2
fi

if [[ -n "${THREADS:-}" ]]; then
    threads="$THREADS"
elif [[ "$(uname -s)" == "Darwin" ]]; then
    threads="$(sysctl -n hw.perflevel0.physicalcpu 2>/dev/null || sysctl -n hw.physicalcpu)"
else
    threads="$(nproc)"
fi

echo "本地大脑：$(basename "$model")"
echo "  端点   http://127.0.0.1:${port}/v1   （wire_api = chat_completions）"
echo "  上下文 ${ctx} · 线程 ${threads} · parallel 1 · 思考已关"

exec llama-server \
    -m "$model" \
    -c "$ctx" \
    --parallel 1 \
    -t "$threads" \
    --reasoning off \
    --port "$port"
