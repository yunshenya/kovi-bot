# 本地大脑运维手册：把宿主接到本地模型上

> **状态：** 历史归档 · 2026-11-21 · 保留 2026-09-20 的 legacy Core 请求与本地模型实验记录，不作为当前部署验收。
>
> Core 内置权重推理与 Rust 三轴盲评入口已退役。当前 surf 通过 `[server_config]` 连接外部模型服务，
> 可用本机或远端的 OpenAI 兼容端点；现用配置与部署入口见[主 README](../README.md#配置)和
> [部署说明](../.github/deploy/README.md#模型服务)。下文的请求形状、性能与未完成事项保留为当时记录。

**这份文档解决什么：** 怎么把宿主（`plugins/model`）从云端强模型切到**本地模型**，
以及**为什么只需要改配置、不需要改代码**——前提是三个点必须对齐。

---

## 1. 结论先说

宿主走的是 **OpenAI 兼容的 `chat/completions`**（`ServerConfig::endpoint()` = `{url}/chat/completions`，
带 `tools` 原生 function-calling 与 `stream: true`）。本地 llama-server 提供同一个端点，
**实测吃下了仓库的真实请求形状**（含工具调用与流式）。

所以切换是：**起服务 → 改配置 → 跑探针**。不需要写新引擎。

---

## 2. 起服务（一条命令）

```bash
scripts/run-local-brain.sh ~/models/gguf/Qwen3.5-4B-Q4_K_M.gguf 8791
```

它把三个必须对齐的点固定下来：

| 点 | 值 | 为什么 |
|---|---|---|
| **思考关掉** | `--reasoning off` | **最容易踩的坑**：思考模型会把 `max_tokens` 全花在 `reasoning_content` 上，可见正文为空。宿主那侧**不报错**，只表现为"她没说话"。必须**在服务端**关，请求里关不掉仓库的形状 |
| 线程 | 物理核（macOS 取 `hw.perflevel0.physicalcpu`） | 逻辑核超配反而更慢；实测基准也都按物理核跑 |
| 槽位与上下文 | `--parallel 1`、`-c 4096` | QQ 场景一个人说话；多 slot 只是白占 KV |

（旧写法 `--chat-template-kwargs '{"enable_thinking":false}'` 在当前构建上已弃用并打警告，
等价功能是 `--reasoning off`。）

---

## 3. 改配置

```toml
[server]
enabled = true
url = "http://127.0.0.1:8791/v1"     # 注意带 /v1：endpoint() 会自己补 /chat/completions
model_name = "local"                  # llama-server 不校验这个名字
wire_api = "chat_completions"
thinking_mode = "auto"                # **必须是 auto**：disabled 会往请求里插 DeepSeek 专用的
                                      # `thinking` 字段（llama-server 实测不拒收，但也不认它，
                                      # 白白多一个 provider 专属字段）
```

密钥：本地服务不需要，`requires_auth = false` 即可。

---

## 4. 验收：跑探针，看四个数

```bash
scripts/probe-local-model.sh ~/models/gguf/Qwen3.5-4B-Q4_K_M.gguf /tmp/probe
```

报告里四件事任一不过就算没接好：

1. **可见正文非空**（探针把空正文判成故障并退出码 3——这正是第 2 节那个坑的症状）；
2. **decode / prefill 吞吐**（决定产品体验，见下表）；
3. **常驻 RSS 与权重文件之比**（决定能不能装进目标机器）；
4. **OpenAI 兼容性**：工具调用返回 `tool_calls`、流式有 SSE 分片。

---

## 5. 实测数字（M2 Pro / llama.cpp 0.4.1 / Qwen3.5-4B Q4_K_M = 2,613 MiB）

| 设备 | prefill | decode | 常驻 RSS | RSS/文件 | 30 token 一条回复 |
|---|---|---|---|---|---|
| Metal（默认） | **409.7 tok/s** | **34.2–36.2 tok/s** | 2,924 MiB | 1.12× | 约 0.9–1.1 s（实测首字 118–205 ms） |
| **CPU（`-ngl 0`）** | 35.4 tok/s | 15.9 tok/s | **5,325 MiB** | **2.03×** | 约 2.6 s |

同机对照 **Qwen2.5-1.5B Q4_K_M（1,066 MiB，CPU）**：prefill 118.4 / decode 55.4 tok/s、
常驻 **2,053 MiB（1.93×）**。

**两条读法**：
- 本地当大脑用 **Metal 档**（4B、2.9 GB、34 tok/s）；
- 云端是纯 CPU，**按权重的 2 倍预留内存**（1.5B ≈ 2.0 GB 可上 4 GB 机器，4B 的 5.3 GB 上不去）。

---

## 6. 回滚

把 `[server].url` 改回云端地址、`thinking_mode` 改回 `disabled`，重启即回。
**没有任何数据迁移**——本地与云端读写的是同一套记忆库。

---

## 7. 还没做（诚实清单）

- **没有真的把宿主跑起来验证**：本机没有 QQ 连接与 Napari/OneBot 环境，
  探针验证的是**请求形状与协议兼容**，不是"她真的在群里说话了"。这一步要在有 QQ 的机器上做。
- **没有测多轮工具链**：只验证了单次工具调用返回 `tool_calls`；
  5 步以上的工具链在 3–4B 档的表现见 [`research/autonomy-and-learning.md`](research/autonomy-and-learning.md)。
- **没有测长上下文**：探针用 4k；长会话下的 KV 与 prefill 成本要另测。
- **persona 未验证**：本地模型能不能"是她"，是 P1 的三轴盲评要回答的问题，
  不是这份运维手册能回答的。
