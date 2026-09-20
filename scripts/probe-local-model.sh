#!/usr/bin/env bash
#
# 本地模型探针：把"这台机器上这个模型到底多快、占多少内存"变成**实测**，而不是推算。
#
# 为什么需要它：设计文档里一度出现"实测 0.3–0.4 s/token"这种数字，来源却是一份自己
# 声明"not a server latency benchmark"的兼容性产物；而公开基准里同规格机器的吞吐
# 有 3.6 倍的离散度。**任何硬件决策都必须落在目标机器自己跑出来的数上。**
#
# 它做四件事：
#   1. llama-bench：prefill（pp）与 decode（tg）的吞吐；
#   2. 起 llama-server，**发一次真实生成**再看结果——模型是**首次请求才加载**的，
#      `/health` 返回 OK 时权重还没进内存（探针跑之前 RSS 只有十几 MB）；
#   3. 记加载前后的 RSS（这才是有意义的那个数，不是日志里打印的预留量）；
#   4. 把三样写进一份 Markdown 报告。
#
# 用法：
#   scripts/probe-local-model.sh <模型.gguf> [输出目录]
# 依赖：llama-bench、llama-server、curl、python3（都由外部提供，不在本仓库依赖里）

set -euo pipefail

model="${1:-}"
out_dir="${2:-}"

if [[ -z "$model" ]]; then
    echo "用法: $0 <模型.gguf> [输出目录]" >&2
    exit 2
fi
if [[ ! -f "$model" ]]; then
    echo "找不到模型文件: $model" >&2
    exit 2
fi

for tool in llama-bench llama-server curl python3; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "缺少依赖: $tool（llama.cpp: brew install llama.cpp）" >&2
        exit 2
    fi
done

# 线程数取**物理核**，不是逻辑核：实测基准都按物理核跑，超配反而更慢。
if [[ "$(uname -s)" == "Darwin" ]]; then
    threads="$(sysctl -n hw.perflevel0.physicalcpu 2>/dev/null || sysctl -n hw.physicalcpu)"
else
    threads="$(lscpu -p=Core,Socket 2>/dev/null | grep -v '^#' | sort -u | wc -l | tr -d ' ')"
    [[ "$threads" -gt 0 ]] || threads="$(nproc)"
fi

# 设备：给了 `PROBE_NGL` 就按它来。**纯 CPU 用 PROBE_NGL=0**——云端没有 GPU，
# 而 macOS 上 llama.cpp 默认会把层放到 Metal 上，两者不是一回事，别混着比。
ngl="${PROBE_NGL:-}"
ngl_args=()
ngl_label="默认"
if [[ -n "$ngl" ]]; then
    ngl_args=(-ngl "$ngl")
    ngl_label="$ngl"
fi

model_name="$(basename "$model" .gguf)"
stamp="$(date -u +%Y%m%dT%H%M%SZ)"
host_name="$(hostname -s)"
if [[ -z "$out_dir" ]]; then
    out_dir="/tmp/local-model-probe-$stamp"
fi
mkdir -p "$out_dir"
report="$out_dir/report-$model_name.md"
bench_json="$out_dir/bench-$model_name.json"

model_bytes="$(wc -c <"$model" | tr -d ' ')"
echo "== 探针开始 =="
echo "模型    : $model ($((model_bytes / 1024 / 1024)) MiB)"
echo "机器    : $host_name / $(uname -m) / 线程 $threads"
echo "输出    : $out_dir"

# ── 1. prefill / decode 吞吐 ────────────────────────────────────────────────
echo "== llama-bench（pp512 / tg128，3 轮）=="
llama-bench -m "$model" -p 512 -n 128 -t "$threads" ${ngl_args[@]+"${ngl_args[@]}"} -r 3 -o json >"$bench_json"
python3 - "$bench_json" <<'PY'
import json, sys
rows = json.load(open(sys.argv[1]))
for row in rows:
    kind = "prefill" if row.get("n_prompt", 0) else "decode"
    print(f"  {kind:8} {row.get('n_prompt', 0):>5} prompt / {row.get('n_gen', 0):>4} gen"
          f"  {row.get('avg_ts', 0):8.2f} tok/s  ±{row.get('stddev_ts', 0):.2f}")
PY

# ── 2. 服务与就绪探针 ───────────────────────────────────────────────────────
port="${PROBE_PORT:-8791}"
echo "== llama-server（端口 ${port}，ctx 4096，parallel 1，ngl ${ngl_label}）=="
# 思考**必须在服务端关**（`--reasoning off`）：思考模型的 reasoning 会吃掉 max_tokens，
# 可见正文可能是空的——宿主那侧表现为"她没说话"，而且不报错。
llama-server -m "$model" -c 4096 --parallel 1 -t "$threads" ${ngl_args[@]+"${ngl_args[@]}"} \
    --reasoning off --port "$port" \
    >"$out_dir/server.log" 2>&1 &
server_pid=$!
# 无论怎么退出都要收尸，否则端口会一直被占。
trap 'kill "$server_pid" 2>/dev/null || true' EXIT

rss_before=""
rss_after=""
for _ in $(seq 1 60); do
    if curl -fsS "http://127.0.0.1:${port}/health" >/dev/null 2>&1; then
        break
    fi
    sleep 1
done
if ! curl -fsS "http://127.0.0.1:${port}/health" >/dev/null 2>&1; then
    echo "  ! 服务没起来，看 $out_dir/server.log" >&2
    exit 1
fi
rss_before="$(ps -o rss= -p "$server_pid" | tr -d ' ')"
echo "  /health 通了，此刻 RSS = $((rss_before / 1024)) MiB"

# **就绪探针**：必须发一次真实生成。只看 /health 会在一块空壳上通过冒烟测试。
started="$(python3 -c 'import time; print(time.time())')"
curl -fsS "http://127.0.0.1:${port}/completion" \
    -H 'Content-Type: application/json' \
    -d '{"prompt":"你好，请用一句话回答。","n_predict":32,"temperature":0}' \
    >"$out_dir/completion.json"
elapsed="$(python3 -c "import time; print(round(time.time() - $started, 3))")"
rss_after="$(ps -o rss= -p "$server_pid" | tr -d ' ')"
python3 - "$out_dir/completion.json" "$elapsed" <<'PY'
import json, sys
payload = json.load(open(sys.argv[1]))
timings = payload.get("timings", {})
text = (payload.get("content") or "").strip().replace("\n", " ")[:60]
print(f"  真实生成成功，墙钟 {sys.argv[2]} s，首字 {timings.get('prompt_ms', 0):.0f} ms，"
      f"decode {timings.get('predicted_per_second', 0):.1f} tok/s")
print(f"  输出: {text!r}")
# **可见正文为空是故障，不是"模型不想说"**：思考被算进预算时就会这样。
if not text:
    print("  ! 可见正文为空：多半是思考没关（服务端加 --chat-template-kwargs "
          "\'{\"enable_thinking\":false}\'），或 max_tokens 太小全被 reasoning 吃掉。")
    sys.exit(3)
PY
echo "  生成一次后 RSS = $((rss_after / 1024)) MiB（这才是常驻量，不是日志里的预留量）"
if [[ "$rss_before" -gt "$((model_bytes / 1024 * 8 / 10))" ]]; then
    echo "  注：本版 llama-server 在 /health 时权重已就位（不是懒加载）；换版本要重测这条，别假定。"
fi

# ── 3. OpenAI 兼容性：用**仓库真实发的调用形状**打一次 ─────────────────────
#
# 这条决定"换本地大脑"是改配置还是要写引擎：宿主走的是 OpenAI 兼容的
# `chat/completions`，带 `tools`（原生 function-calling）与 `stream: true`。
# 本地服务吃不下这个形状，前面测的吞吐就没有意义。
echo "== OpenAI 兼容性（tools + stream）=="
cat >"$out_dir/chat_request.json" <<'JSON'
{
  "model": "local",
  "messages": [
    {"role": "system", "content": "你可以调用工具。"},
    {"role": "user", "content": "现在几点了？用工具查。"}
  ],
  "tools": [
    {
      "type": "function",
      "function": {
        "name": "get_time",
        "description": "查询当前时间",
        "parameters": {"type": "object", "properties": {}, "required": []}
      }
    }
  ],
  "tool_choice": "auto",
  "max_tokens": 64,
  "stream": false
}
JSON
curl -fsS "http://127.0.0.1:${port}/v1/chat/completions" \
    -H 'Content-Type: application/json' \
    --data-binary "@$out_dir/chat_request.json" >"$out_dir/chat_response.json"
python3 - "$out_dir/chat_response.json" <<'PY'
import json, sys
payload = json.load(open(sys.argv[1]))
choice = (payload.get("choices") or [{}])[0]
message = choice.get("message") or {}
calls = message.get("tool_calls") or []
text = (message.get("content") or "").strip().replace("\n", " ")
if calls:
    name = (calls[0].get("function") or {}).get("name", "?")
    print(f"  ✓ 工具调用：{name}（OpenAI 兼容的 tool_calls）")
else:
    print(f"  · 未触发工具调用，返回正文：{text[:60]!r}")
    print("    （模型可以不调工具；这条只证明**协议可用**，不证明它一定会调）")
PY

# 流式：宿主是 stream:true，SSE 解析在它那一侧，这里只确认服务会推分片。
python3 - "$out_dir/chat_request.json" "$out_dir/stream_request.json" <<'PY'
import json, sys
body = json.load(open(sys.argv[1]))
body["stream"] = True
del body["tools"]
del body["tool_choice"]
json.dump(body, open(sys.argv[2], "w"))
PY
stream_chunks="$(curl -fsS -N "http://127.0.0.1:${port}/v1/chat/completions" \
    -H 'Content-Type: application/json' \
    --data-binary "@$out_dir/stream_request.json" | grep -c '^data: ' || true)"
echo "  SSE 分片数：${stream_chunks}（>1 即流式可用）"

# ── 4. 报告 ─────────────────────────────────────────────────────────────────
{
    echo "# 本地模型探针报告"
    echo
    echo "- 时间：$stamp"
    echo "- 机器：$host_name / $(uname -m) / $(uname -sr) / 线程 $threads"
    echo "- 模型：\`$(basename "$model")\`（$((model_bytes / 1024 / 1024)) MiB）"
    echo "- 设备：ngl = ${ngl_label}（\`PROBE_NGL=0\` 即纯 CPU；不设即 llama.cpp 默认）"
    echo
    echo "## 吞吐（llama-bench，3 轮）"
    echo
    echo '```'
    python3 - "$bench_json" <<'PY'
import json, sys
for row in json.load(open(sys.argv[1])):
    kind = "prefill" if row.get("n_prompt", 0) else "decode"
    print(f"{kind:8} {row.get('n_prompt', 0):>5} prompt / {row.get('n_gen', 0):>4} gen"
          f"  {row.get('avg_ts', 0):8.2f} tok/s  ±{row.get('stddev_ts', 0):.2f}")
PY
    echo '```'
    echo
    echo "## 常驻内存（RSS）"
    echo
    echo "| 时刻 | RSS | 与权重文件之比 |"
    echo "|---|---|---|"
    echo "| \`/health\` 通过 | $((rss_before / 1024)) MiB | $(python3 -c "print(f'{$rss_before * 1024 / $model_bytes:.2f}x')") |"
    echo "| 真实生成之后 | $((rss_after / 1024)) MiB | $(python3 -c "print(f'{$rss_after * 1024 / $model_bytes:.2f}x')") |"
    echo
    echo "> **别按服务日志里的 buffer size 给机器定容**——那是预留量不是 RSS。"
    echo "> **也别假定 \`/health\` 通过就代表权重已加载**：本探针同一台机器上换构建/换设备"
    echo "> 得到过两种行为（懒加载与非懒加载），所以这里两个时刻都记，让数字自己说话。"
    echo "> \`-ngl 0\`（纯 CPU）时权重可能另有一份 repack 副本，RSS 会显著大于文件大小——"
    echo "> 云端按内存定容时**必须**用 CPU 档的数，不能用 GPU 档的。"
    echo
    echo "## OpenAI 兼容性"
    echo
    echo "- 端点：\`/v1/chat/completions\`（仓库走的就是这条）"
    echo "- 工具调用（\`tools\` + \`tool_choice:auto\`）：见 \`$out_dir/chat_response.json\`"
    echo "- 流式（\`stream:true\`）：SSE 分片 ${stream_chunks} 个"
    echo
    echo "## 原始产物"
    echo
    echo "- \`$bench_json\`"
    echo "- \`$out_dir/completion.json\`（含 timings）"
    echo "- \`$out_dir/server.log\`"
    echo "- \`$out_dir/chat_request.json\` / \`$out_dir/chat_response.json\`（兼容性取证）"
} >"$report"

echo "== 探针完成 =="
echo "报告: $report"
