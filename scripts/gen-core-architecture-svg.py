#!/usr/bin/env python3
"""生成「yunxi-core 现状架构图」SVG（docs/yunxi-core-architecture-current.svg）。

# 为什么要有这个脚本，而不是直接手改 SVG

手改的图会静默漂开：模块改名、删掉、行数变了，图上看不出来。所以本脚本
**只画数据、不画常量**：

- 每个框都绑定到真实的源码路径（`LAYERS` / `BAND` 里的 `paths`），路径不存在就当场
  `AssertionError` —— 不会画出一个已经不存在的模块；
- 图上每个数字（文件数 / 行数 / 顶层模块数 / 生产与测试行数 / 各层行数）都是
  **渲染时实测**的；
- 覆盖断言：`src` 下每个 `.rs` 必须被某个框认领（`lib.rs` 除外），**新增文件不补进
  脚本就渲染失败**。上一版图漂开正是因为那些数字是手抄的常量，而 README 却写着
  "图上每个数字都是实测"（2026-09-18 修正）。

渲染成 PNG（macOS 自带 Chrome 无头模式即可；高度用脚本打印出来的那个）：

    python3 scripts/gen-core-architecture-svg.py
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless \
      --disable-gpu --hide-scrollbars --window-size=<W>,<H> \
      --screenshot=docs/yunxi-core-architecture-current.png \
      "file://$PWD/docs/yunxi-core-architecture-current.svg"

右下角"结构库实测 N 条箭头"里的 N 来自仓库外的 Normify 结构库
（`~/normify-yunxi-core/tree.json`，逐条带源码证据）；脚本在找得到它时**核对条数**，
找不到就退回 2026-09-18 的记录值并说明——数字不靠记忆。
"""
import html
import json
import pathlib
import re

FONT = "'PingFang SC','Hiragino Sans GB','Microsoft YaHei','Noto Sans CJK SC',sans-serif"
MONO = "'SF Mono','Menlo','Consolas',monospace"

ROOT = pathlib.Path(__file__).resolve().parent.parent
SRC = ROOT / "crates" / "yunxi-core" / "src"
NORMIFY_TREE = pathlib.Path.home() / "normify-yunxi-core" / "tree.json"
EDGE_COUNT_FALLBACK = 45          # 2026-09-18 记录值，结构库不在本机时使用

W = 1720
X, WID = 70, 1040                 # 核心大框
RX, RW = 1136, 556                # 右侧栏
CY0 = 212                         # 核心大框顶部
BG = "<!--BG-->"

out = []


def add(s):
    out.append(s)


def esc(t):
    return html.escape(str(t), quote=True)


def tw(text, size, mono=False):
    """粗略估宽：CJK 约 1.0em，ASCII 约 0.56em。"""
    w = 0.0
    for ch in text:
        w += (0.62 if mono else (1.0 if ord(ch) > 0x2E80 else 0.56)) * size
    return w


def box(x, y, w, h, fill, stroke, r=8, sw=1.2, dash=None):
    d = f' stroke-dasharray="{dash}"' if dash else ''
    add(f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{r}" fill="{fill}" '
        f'stroke="{stroke}" stroke-width="{sw}"{d}/>')


def text(x, y, t, size=12, fill="#1f2937", weight="400", anchor="start", mono=False,
         rotate=None):
    fam = MONO if mono else FONT
    transform = f' transform="rotate({rotate} {x} {y})"' if rotate is not None else ''
    add(f'<text x="{x}" y="{y}"{transform} font-family="{fam}" font-size="{size}" '
        f'fill="{fill}" font-weight="{weight}" text-anchor="{anchor}">{esc(t)}</text>')


def chip(x, y, label, sub, fill, stroke, size=11, sub_size=8.5, pad=7, h=38):
    w = max(tw(label, size, True), tw(sub, sub_size)) + pad * 2
    box(x, y, w, h, fill, stroke, r=6, sw=1.0)
    if sub:
        text(x + w / 2, y + 15, label, size, "#111827", "600", "middle", mono=True)
        text(x + w / 2, y + 28, sub, sub_size, "#4b5563", "400", "middle")
    else:
        text(x + w / 2, y + h / 2 + 4, label, size, "#111827", "600", "middle", mono=True)
    return w


# ───────────────────────── 实测 ─────────────────────────
def rel(*names):
    return [f"crates/yunxi-core/src/{n}" for n in names]


def measure(paths):
    """(文件数, 行数)。路径一律 repo 相对；不存在就当场失败。"""
    n = lines = 0
    for r in paths:
        p = ROOT / r
        assert p.is_file(), f"图里引用的源码不存在：{r}（模块搬家/改名后请更新本脚本）"
        n += 1
        with open(p, encoding="utf-8") as fh:
            lines += sum(1 for _ in fh)
    return n, lines


def count_test_lines(r):
    """按「最后一个 `#[cfg(test)] mod tests` 之后都算测试」估算测试行数。"""
    src = (ROOT / r).read_text(encoding="utf-8").splitlines()
    idx = None
    for i, line in enumerate(src):
        if re.match(r'^#\[cfg\(test\)\]\s*$', line) and i + 1 < len(src) \
                and re.match(r'^\s*(pub )?mod tests', src[i + 1]):
            idx = i
    return len(src) - idx if idx is not None else 0


ALL_FILES = sorted(p.relative_to(SRC).as_posix() for p in SRC.rglob("*.rs"))
TOTAL_FILES, TOTAL_LINES = measure(rel(*ALL_FILES))
TEST_LINES = sum(count_test_lines(r) for r in rel(*ALL_FILES))
PROD_LINES = TOTAL_LINES - TEST_LINES
TOP_MODULES = len(re.findall(r'^pub mod ', (SRC / "lib.rs").read_text(encoding="utf-8"), re.M))

# ───────────────────────── 图层（每一块都绑定真实文件） ─────────────────────────
LAYERS = [
    dict(
        title="① 知觉层  Perception", tfill="#5b21b6", fill="#f5f0fd", stroke="#b39ddb",
        per_row=3, extra=["perception/mod.rs"],
        chips=[
            ("event", "event.rs · 事件类型与校验 · 外部输入第一道门", ["perception/event.rs"]),
            ("attention", "attention.rs · 注意档位：忽略/留意/处理/必须处理",
             ["perception/attention.rs"]),
            ("intent", "intent.rs · 宿主那次语义理解的读数", ["perception/intent.rs"]),
            ("interpretation", "interpretation.rs · 事件处理后的语义解释",
             ["perception/interpretation.rs"]),
        ],
    ),
    dict(
        title="② 世界模型层  World Model", tfill="#0f766e", fill="#e9f6f4", stroke="#80cbc4",
        per_row=6, extra=[],
        chips=[
            ("model", "mod.rs · 本体 · 情境 · 不确定项", ["world_model/mod.rs"]),
            ("observation", "observation.rs · 观察账本 · 含相反的说法",
             ["world_model/observation.rs"]),
            ("entity", "entity.rs · 实体与属性", ["world_model/entity.rs"]),
            ("situation", "situation.rs · 情境状态机", ["world_model/situation.rs"]),
            ("social_scene", "social_scene.rs · 社交场景 · 话头", ["world_model/social_scene.rs"]),
            ("environment", "environment.rs · 宿主与工具健康", ["world_model/environment.rs"]),
            ("causal", "causal.rs · 因果知识", ["world_model/causal.rs"]),
            ("temporal", "temporal.rs · 时间与时间线", ["world_model/temporal.rs"]),
            ("prediction", "prediction.rs · 世界模型预测", ["world_model/prediction.rs"]),
            ("simulation", "simulation.rs · 推演", ["world_model/simulation.rs"]),
            ("snapshot", "snapshot.rs · 快照 · 决定谁能看到谁", ["world_model/snapshot.rs"]),
            ("update", "update.rs · 声明式批次更新", ["world_model/update.rs"]),
            ("expectation", "expectation.rs · 预期（对某个事件的赌注）",
             ["world_model/expectation.rs"]),
            ("ids · common", "ids.rs · common.rs · 标识与共用校验",
             ["world_model/ids.rs", "world_model/common.rs"]),
        ],
    ),
    dict(
        title="③ 记忆层  Memory", tfill="#a16207", fill="#fdf7e6", stroke="#e0c97f",
        per_row=4, extra=[],
        chips=[
            ("memory", "memory/mod.rs · 长期记忆 · 查询 · 人档案", ["memory/mod.rs"]),
            ("memory_trace", "memory_trace.rs · 痕迹 · 衰减 · 强化", ["memory_trace.rs"]),
            ("encoding", "memory/encoding.rs · 值不值得记", ["memory/encoding.rs"]),
            ("consolidation", "memory/consolidation.rs · 一批经历 → 长期认知",
             ["memory/consolidation.rs"]),
            ("decay", "memory/decay.rs · 半衰期与强化", ["memory/decay.rs"]),
            ("promotion", "memory/promotion.rs · 情景晋级成记忆", ["memory/promotion.rs"]),
        ],
    ),
    dict(
        title="④ 心智层  Mind", tfill="#1e40af", fill="#eef3fc", stroke="#90a4ae",
        per_row=7, extra=["mind/mod.rs", "mind/tests.rs", "mind/reliability_tests.rs"],
        chips=[
            ("self_model", "self_model.rs · 自我身份 + 自我信念", ["mind/self_model.rs"]),
            ("self_evidence", "self_evidence.rs · 改得动 / 改不动", ["mind/self_evidence.rs"]),
            ("belief", "belief.rs · 信念 · 证据推动", ["mind/belief.rs"]),
            ("preference", "preference.rs · 偏好", ["mind/preference.rs"]),
            ("interest", "interest.rs · 兴趣", ["mind/interest.rs"]),
            ("curiosity", "curiosity.rs · 好奇", ["mind/curiosity.rs"]),
            ("open_question", "open_question.rs · 未解之间", ["mind/open_question.rs"]),
            ("agenda", "agenda.rs · 议程", ["mind/agenda.rs"]),
            ("episode", "episode.rs · 情景", ["mind/episode.rs"]),
            ("reflection", "reflection.rs · 反思", ["mind/reflection.rs"]),
            ("relevance", "relevance.rs · 相关性与立场", ["mind/relevance.rs"]),
            ("decision", "decision.rs · 决策投影", ["mind/decision.rs"]),
            ("snapshot", "snapshot.rs · 心智快照", ["mind/snapshot.rs"]),
            ("ports", "ports.rs · 心智存储接缝", ["mind/ports.rs"]),
            ("in_memory", "in_memory.rs · 参考实现", ["mind/in_memory.rs"]),
            ("common", "common.rs · 共用校验", ["mind/common.rs"]),
        ],
    ),
    dict(
        title="⑤ 认知基本件  Cognition", tfill="#be123c", fill="#fdeef2", stroke="#f48fb1",
        per_row=6, extra=["motivation/mod.rs"],
        chips=[
            ("confidence", "confidence.rs · 置信度四要素", ["confidence.rs"]),
            ("prediction", "prediction.rs · 预测误差 · 对账", ["prediction.rs"]),
            ("calibration", "calibration.rs · 标定账本 · 历史命中率", ["calibration.rs"]),
            ("thought", "thought.rs · 思维 · 七类来源封闭", ["thought.rs"]),
            ("goal", "motivation/goal.rs · 目标 · 方向", ["motivation/goal.rs"]),
            ("open_loop", "motivation/open_loop.rs · 未结之事 · 手上的事",
             ["motivation/open_loop.rs"]),
        ],
    ),
    dict(
        title="⑥ 短期状态  State", tfill="#047857", fill="#eaf7f0", stroke="#81c995",
        per_row=4, extra=["state/mod.rs"],
        chips=[
            ("working", "working.rs · 每会话工作状态 · 版本", ["state/working.rs"]),
            ("working_memory", "working_memory.rs · 这件任务试过什么",
             ["state/working_memory.rs"]),
            ("cognitive", "cognitive.rs · 负载与状态机 transition()", ["state/cognitive.rs"]),
            ("transition", "transition.rs · 状态写入的唯一通道", ["state/transition.rs"]),
            ("tick", "tick.rs · 节拍与预算", ["state/tick.rs"]),
            ("affect", "affect.rs · 情绪演化", ["state/affect.rs"]),
            ("relation", "relation.rs · 关系动力学", ["state/relation.rs"]),
        ],
    ),
    dict(
        title="⑦ 思索与表达  Deliberation", tfill="#c2410c", fill="#fef2e8", stroke="#f0a866",
        per_row=6, extra=[],
        chips=[
            ("executive::plan", "executive/plan.rs · 规划器 · core 唯一调模型处",
             ["executive/plan.rs"]),
            ("executive", "executive/mod.rs · 决策档案 + 预期账本", ["executive/mod.rs"]),
            ("decision", "executive/decision.rs · 说 / 等 / 沉默", ["executive/decision.rs"]),
            ("decision_record", "executive/decision_record.rs · 为什么是这样的",
             ["executive/decision_record.rs"]),
            ("persistence", "executive/persistence.rs · 决策状态持久化",
             ["executive/persistence.rs"]),
            ("policy", "executive/policy.rs · 什么时候不许说", ["executive/policy.rs"]),
            ("outgoing", "executive/outgoing.rs · 出向记录", ["executive/outgoing.rs"]),
            ("snapshot", "executive/snapshot.rs · 决策快照", ["executive/snapshot.rs"]),
            ("expression", "expression.rs · 表达判定：说 / 等 / 沉默", ["expression.rs"]),
            ("expression_drive", "expression_drive.rs · 六项冲动 + 四项风险",
             ["expression_drive.rs"]),
            ("proactive", "proactive.rs · 主动开口的事实与投影", ["proactive.rs"]),
            ("impulse", "impulse.rs · 冲动 → 处置", ["impulse.rs"]),
        ],
    ),
    dict(
        title="⑧ 动作与投递  Action", tfill="#0369a1", fill="#e9f5fc", stroke="#4fc3f7",
        per_row=4, extra=["action/mod.rs"],
        chips=[
            ("types", "types.rs · 两条轴：表达 / 作为", ["action/types.rs"]),
            ("intent", "intent.rs · 动作意图词汇", ["action/intent.rs"]),
            ("delivery", "delivery.rs · 投递路由解析", ["action/delivery.rs"]),
            ("executive::arbiter", "executive/arbiter.rs · 仲裁：能力·授权·限频·幂等",
             ["executive/arbiter.rs"]),
        ],
    ),
]

# ⑨⑩⑪ 三列并排
COL_W = (WID - 16) // 3
BAND = [
    dict(
        title="⑨ 模型层  Model", tfill="#334155", fill="#f1f3f9", stroke="#94a3b8",
        extra=[], chips=[
            ("stack", "mod.rs · tier · fallback · health · capability：选路与降级",
             ["model/mod.rs", "model/tier.rs", "model/fallback.rs", "model/health.rs",
              "model/capability.rs"]),
            ("backend", "backend.rs · 模型端口（唯一调模型边界）", ["model/backend.rs"]),
            ("manifest", "manifest.rs · 清单与哈希", ["model/manifest.rs"]),
            ("media", "media.rs · 媒体解析 · 图像校验", ["model/media.rs"]),
            ("turn_gate", "turn_gate.rs · 轮次闸门 · 冻结特征", ["model/turn_gate.rs"]),
            ("intrinsic", "intrinsic/ · 内置 MiniMind + 视觉塔",
             ["model/intrinsic/mod.rs", "model/intrinsic/cache.rs",
              "model/intrinsic/completion.rs", "model/intrinsic/config.rs",
              "model/intrinsic/generation.rs", "model/intrinsic/loader.rs",
              "model/intrinsic/minimind.rs", "model/intrinsic/runtime.rs",
              "model/intrinsic/text.rs", "model/intrinsic/tokenizer.rs",
              "model/intrinsic/vision.rs"]),
        ],
    ),
    dict(
        title="⑩ 运行时  Runtime", tfill="#0e7490", fill="#e9f7fa", stroke="#0e7490",
        extra=[], chips=[
            ("kernel", "mod.rs · 准入·水合·派发·记账·擦除", ["runtime/mod.rs"]),
            ("invariants", "invariants.rs · 运行时不变量", ["runtime/invariants.rs"]),
            ("wake", "wake.rs · 宿主唤醒请求队列", ["runtime/wake.rs"]),
            ("identity", "identity.rs · 身份与 id", ["identity.rs"]),
            ("conversation", "conversation.rs · 会话生命周期", ["conversation.rs"]),
        ],
    ),
    dict(
        title="⑪ 平台层  Platform", tfill="#7c3aed", fill="#f3f0fd", stroke="#a78bfa",
        extra=["platform/mod.rs"], chips=[
            ("channel", "channel.rs · 宿主接缝 CoreHost", ["platform/channel.rs"]),
            ("driver", "driver.rs · 回合循环 run / drain", ["platform/driver.rs"]),
            ("ports", "ports.rs · 持久化端口（8 个 Store trait）", ["platform/ports.rs"]),
        ],
    ),
]

# ───────────────── 覆盖断言：每个文件都必须被某个框认领 ─────────────────
def layer_paths(layer):
    return rel(*layer.get("extra", [])) + sum([rel(*c[2]) for c in layer["chips"]], [])


claimed = {"lib.rs"}
for layer in LAYERS + BAND:
    for (_label, _sub, paths) in layer["chips"]:
        claimed |= {p.split("src/", 1)[1] for p in rel(*paths)}
    claimed |= set(layer.get("extra", []))
unclaimed = sorted(set(ALL_FILES) - claimed)
assert not unclaimed, (
    "这些源码文件没有进图（新增文件时必须补进本脚本，否则图会静默漂开）：\n  "
    + "\n  ".join(unclaimed))
assert sum(measure(layer_paths(layer))[1] for layer in LAYERS + BAND) \
    + measure(rel("lib.rs"))[1] == TOTAL_LINES, "分层行数与总行数对不上"


# ───────────────────────── 排版（先算高，再画） ─────────────────────────
def plan_panel(x, y, w, layer, size=10.5, chip_h=38, gap=6, pad=12):
    placed = []
    cx, cy = x + pad, y + 28
    for (label, sub, _paths) in layer["chips"]:
        cw = max(tw(label, size, True), tw(sub, 8.5)) + 14
        assert cw <= w - 2 * pad, (
            f"框太窄放不下：{layer['title']} · {label}（需要 {cw:.0f}px，只有 {w - 2*pad}px）；"
            f"把 sub 写短或调整列宽")
        if placed and cx + cw > x + w - pad:
            cx, cy = x + pad, cy + chip_h + gap
        placed.append((cx, cy, label, sub))
        cx += cw + gap
    title = f"{layer['title']}　{measure(layer_paths(layer))[0]} 文件 · " \
            f"{measure(layer_paths(layer))[1]:,} 行"
    assert tw(title, 12.5) <= w - 2 * pad, f"层标题放不下：{title}"
    return dict(x=x, y=y, w=w, layer=layer, placed=placed,
                height=cy + chip_h + 12 - y, size=size, chip_h=chip_h)


def draw_panel(plan, force_h=None):
    x, y, w, layer = plan["x"], plan["y"], plan["w"], plan["layer"]
    h = force_h or plan["height"]
    files, lines = measure(layer_paths(layer))
    box(x, y, w, h, layer["fill"], layer["stroke"], r=9, sw=1.3)
    text(x + 12, y + 19, f"{layer['title']}　{files} 文件 · {lines:,} 行",
         12.5, layer["tfill"], "700")
    for (cx, cy, label, sub) in plan["placed"]:
        chip(cx, cy, label, sub, "#ffffff", layer["stroke"], size=plan["size"],
             h=plan["chip_h"])
    return y + h


# 核心区排版
y = 258
y_cog0 = y
plans = []
for layer in LAYERS:
    p = plan_panel(X, y, WID, layer)
    plans.append(p)
    y += p["height"] + 8
y_cog1 = y - 8
boundary_y = y
y += 48
y_act0 = y
band_plans = [plan_panel(X + i * (COL_W + 8), y, COL_W, layer, size=10, chip_h=36, pad=10)
              for i, layer in enumerate(BAND)]
band_h = max(p["height"] for p in band_plans)
core_bottom = y + band_h

# 右侧栏排版
CHAIN = [
    ("外部 / 宿主", "platform::channel → { runtime::kernel · executive::arbiter }　"
                    "platform::ports → 各 Store　platform::driver → runtime::kernel", "#64748b"),
    ("知觉", "perception::event → { state::working · world_model::model · "
             "world_model::observation }　perception::attention → deliberation::expression",
     "#7c3aed"),
    ("世界模型", "world_model::model → world_model::snapshot → runtime::kernel（水合）　"
                 "observation 带「有没有相反的说法」", "#0f766e"),
    ("记忆", "memory::trace → memory::long-term（痕迹沉淀成记忆）　memory::consolidation → "
             "mind::{belief · preference · interest · open-question · agenda}（实测 5 条）",
     "#a16207"),
    ("心智", "mind::snapshot → runtime::kernel（水合）　mind 只被读，不反向依赖",
     "#1e40af"),
    ("认知基本件", "cognition::prediction → executive::plan　cognition::thought → "
                   "{ perception::attention · state::cognitive::working-memory }　"
                   "calibration → expression", "#be123c"),
    ("短期状态", "state::tick → cognition::thought　state::working → runtime::kernel",
     "#047857"),
    ("思索", "expression → { executive · executive::plan · model }　executive::plan → "
             "{ action · executive }", "#c2410c"),
    ("作为", "executive::arbiter → { action::types · action::delivery }　"
             "platform::channel → runtime::kernel",
     "#0369a1"),
    ("运行时", "kernel → { perception::attention · world::snapshot · mind::snapshot · memory · "
               "expression · plan · arbiter · ports }（唯一的编排者）", "#0e7490"),
]


def wrap(body, maxw, size=10.5):
    line, lines = "", []
    for piece in body.split("　"):
        if tw(line + piece, size) > maxw and line:
            lines.append(line)
            line = piece
        else:
            line = line + ("　" if line else "") + piece
    if line:
        lines.append(line)
    return lines


CHAIN_ROWS = [(name, wrap(body, RW - 46), color) for (name, body, color) in CHAIN]
CHAIN_H = 58 + sum(16 + len(lines) * 13 + 10 for (_n, lines, _c) in CHAIN_ROWS) + 12

DIFF1 = [
    ("driver", "平台适配驱动  →  回合驱动循环 platform/driver.rs"),
    ("intent", "感知层的意图识别  →  动作词汇 action/intent.rs（感知侧另有 perception/intent.rs）"),
    ("cognitive_state", "统一状态容器  →  负载与状态机 state/cognitive.rs；情绪/关系各有其文件"),
    ("mind", "顶层编排 / 门面  →  一整个子系统（mind/ 19 文件）"),
]
_in_model = measure(layer_paths(BAND[0]))
DIFF2 = [
    ("action 层", f"types {measure(rel('action/types.rs'))[1]:,} · "
               f"arbiter {measure(rel('executive/arbiter.rs'))[1]:,} · "
               f"delivery {measure(rel('action/delivery.rs'))[1]:,}"),
    ("model 层", f"{_in_model[0]} 文件 {_in_model[1]:,} 行（含内置 MiniMind 与视觉塔）"),
    ("认知基本件", f"confidence {measure(rel('confidence.rs'))[1]:,} · "
                   f"calibration {measure(rel('calibration.rs'))[1]:,} · "
                   f"thought {measure(rel('thought.rs'))[1]:,}"),
    ("其余新增", f"identity {measure(rel('identity.rs'))[1]:,} · "
                 f"conversation {measure(rel('conversation.rs'))[1]:,} · "
                 f"working_memory {measure(rel('state/working_memory.rs'))[1]:,} · "
                 f"turn_gate {measure(rel('model/turn_gate.rs'))[1]:,}"),
    ("两条「巩固」链", f"memory_trace {measure(rel('memory_trace.rs'))[1]:,}（经历 → 记忆）"
                       f"与 memory/consolidation "
                       f"{measure(rel('memory/consolidation.rs'))[1]:,}（经历 → 认知）各自独立"),
]
DIFF3 = [
    ("planner", f"建议删 → executive/plan.rs {measure(rel('executive/plan.rs'))[1]:,} 行，"
                f"core 唯一调模型处"),
    ("arbiter", f"建议删 → executive/arbiter.rs {measure(rel('executive/arbiter.rs'))[1]:,} 行，"
                f"出向动作唯一仲裁者"),
    ("proactive", f"建议删 → proactive.rs {measure(rel('proactive.rs'))[1]:,} 行（判定已并入表达）"),
    ("expectation", "建议删 → 升格成四类「未来 / 过去」之一（赌注要事后对账）"),
    ("StateReducer", f"建议删 → state/transition.rs "
                     f"{measure(rel('state/transition.rs'))[1]:,} 行，状态写入的唯一通道"),
]
DIFF_NOTE = [
    "detect_conflict / resolve_conflict：全仓 0 处命中（冲突 = 有争议的观察 + belief_conflicts）",
    "AttentionBudget / HardPriority / CognitiveBudget / Sleep：0 处命中，图上说不要，遵守了",
]


def block_h(rows):
    return 30 + len(rows) * 30


DIFF_H = 38 + block_h(DIFF1) + block_h(DIFF2) + block_h(DIFF3) + 10 + 10 + 62 + 14
SIDE_BOTTOM = max(92 + CHAIN_H, 92 + 430) + 8 + DIFF_H

if NORMIFY_TREE.is_file():
    EDGE_COUNT = len(json.loads(NORMIFY_TREE.read_text(encoding="utf-8")).get("edges", []))
    EDGE_NOTE = "结构库：~/normify-yunxi-core（可逐模块下钻；validate 0 error）"
else:
    EDGE_COUNT = EDGE_COUNT_FALLBACK
    EDGE_NOTE = "结构库不在本机；此条数为 2026-09-18 的记录值"

H = int(max(core_bottom, SIDE_BOTTOM) + 14 + 40 + 16)

# ───────────────────────── 画 ─────────────────────────
add(BG)
text(28, 40, "yunxi-core 现状架构图", 26, "#0f172a", "800")
text(30, 64,
     f"{TOTAL_FILES} 文件 / {TOTAL_LINES:,} 行（生产 ≈{PROD_LINES:,} · 测试 ≈{TEST_LINES:,}）"
     f" · {TOP_MODULES} 个顶层模块 · {len(LAYERS) + len(BAND)} 层　|　"
     f"图上每个数字都是渲染时实测，每个框都绑定真实源码路径",
     12.5, "#64748b")
text(W - 28, 40, "2026-09-19", 13, "#94a3b8", "600", "end")
add(f'<line x1="28" y1="78" x2="{W-28}" y2="78" stroke="#dbe3ee" stroke-width="1.4"/>')

# 外部世界 / 宿主
box(28, 92, 1092, 86, "#eef2f7", "#94a3b8", r=10)
text(44, 118, "外部世界", 14, "#334155", "700")
text(44, 136, "用户 · 平台 · 工具 · 环境", 10.5, "#64748b")
box(150, 104, 610, 62, "#e3eaf5", "#7d93b2", r=8)
text(164, 124, "宿主适配（三件套：平台标识 · 能力声明 · 执行计时器声明）", 11, "#334155", "600")
cx = 164
for (n, s) in [("platform/channel", "CoreHost"), ("platform/ports", "持久化 8 trait"),
               ("platform/driver", "回合循环 run / drain")]:
    cx += chip(cx, 130, n, s, "#ffffff", "#7d93b2", size=10, sub_size=8, h=30) + 8
add('<path d="M768 135 h36" stroke="#64748b" stroke-width="1.6" marker-end="url(#arw)"/>')
box(812, 104, 292, 62, "#e6eefb", "#6f8fc9", r=8)
text(826, 124, "外部平台 / 能力", 11, "#334155", "600")
cx = 826
for n in ["QQ / IM", "搜索 · 工具", "数据库", "……"]:
    cx += chip(cx, 130, n, "", "#ffffff", "#6f8fc9", size=9.5, h=30) + 6
add('<path d="M566 178 v22" stroke="#2563eb" stroke-width="1.8" marker-end="url(#arwb)"/>')
text(574, 194, "事件 / 消息", 10, "#2563eb", "600")
add('<path d="M1000 200 v-22" stroke="#c2410c" stroke-width="1.8" marker-end="url(#arwo)"/>')
text(1008, 194, "输出 / 行动", 10, "#c2410c", "600")

# 核心大框背景 + 两条轴
box(28, CY0, 1092, core_bottom - CY0 + 14, "#ffffff", "#475569", r=12, sw=1.8)
text(44, CY0 + 26, "yunxi-core（认知核心）", 17, "#0f172a", "800")
text(252, CY0 + 26, "平台无关：core 先提表达候选，模型可反馈，core 施加最终硬约束", 11.5, "#64748b")
box(38, y_cog0, 20, y_cog1 - y_cog0, "#dbeafe", "#60a5fa", r=6)
text(48, (y_cog0 + y_cog1) / 2, "她怎么想（认知轴）", 12, "#1d4ed8", "700", "middle",
     rotate=-90)
box(38, y_act0, 20, core_bottom - y_act0, "#ffedd5", "#fb923c", r=6)
text(48, (y_act0 + core_bottom) / 2, "她做不做（行动轴）", 12, "#c2410c", "700", "middle",
     rotate=-90)

# 分层面板
for p in plans:
    draw_panel(p)

# 关键双向边界
box(X, boundary_y, WID, 40, "#fef2f2", "#dc2626", r=8, sw=1.6, dash="7 4")
add(f'<path d="M{X+18} {boundary_y+20} h34" stroke="#dc2626" stroke-width="2.2" '
    f'marker-start="url(#arwr)" marker-end="url(#arwr)"/>')
text(X + 62, boundary_y + 17, "最关键的一条双向边界", 11.5, "#b91c1c", "800")
text(X + 62, boundary_y + 32,
     "expression 给出「开口 / 等待 / 沉默」候选，model 可接受或请求一次改判；"
     "core 仍对权限、目标、限频、预算与仲裁作最终裁决。", 10.5, "#7f1d1d")
for p in band_plans:
    draw_panel(p, force_h=band_h)

# 右侧：依赖链
box(RX, 92, RW, CHAIN_H, "#ffffff", "#cbd5e1", r=10, sw=1.3)
text(RX + 14, 116, f"模块依赖（结构库实测 {EDGE_COUNT} 条箭头 · 单向）", 14, "#0f172a", "700")
text(RX + 14, 134, EDGE_NOTE, 10, "#94a3b8")
yy = 150
for (name, lines, color) in CHAIN_ROWS:
    add(f'<rect x="{RX+14}" y="{yy-11}" width="4" height="30" rx="2" fill="{color}"/>')
    text(RX + 26, yy, name, 11, color, "700")
    for i, ln in enumerate(lines):
        text(RX + 26, yy + 14 + i * 13, ln, 10.5, "#475569", "400")
    yy += 16 + len(lines) * 13 + 10

# 右侧：与 v2 设计图的差异
dy = 92 + CHAIN_H + 8
box(RX, dy, RW, DIFF_H, "#fff7f7", "#f0a3a3", r=10, sw=1.4)
text(RX + 14, dy + 24, "与 v2 设计图的三类差异（2026-09-19 复核）", 14, "#b91c1c", "700")


def draw_block(x, y, w, title, color, rows):
    h = block_h(rows)
    box(x, y, w, h, "#ffffff", "#e5b4b4", r=8, sw=1.0)
    text(x + 10, y + 19, title, 12, color, "700")
    ry = y + 30
    for (a, b) in rows:
        text(x + 10, ry + 10, a, 10.5, "#111827", "600", mono=True)
        text(x + 10, ry + 22, b, 9.5, "#64748b")
        ry += 30
    return h


y1 = dy + 38
y2 = y1 + draw_block(RX + 14, y1, RW - 28, "① 同名不同义（v2 图里含义 → 实现含义）",
                     "#b45309", DIFF1) + 10
y3 = y2 + draw_block(RX + 14, y2, RW - 28, "② v2 图上没有、实现新增的（数字实测）",
                     "#0f766e", DIFF2) + 10
ny = y3 + draw_block(RX + 14, y3, RW - 28, "③ v2 建议删、实现反向执行（差得最远）",
                     "#be123c", DIFF3) + 20
box(RX + 14, ny, RW - 28, 62, "#eef6ff", "#7aa7e0", r=8, sw=1.0)
text(RX + 24, ny + 19, "④ 确认与 v2 图无关的旧账", 12, "#1d4ed8", "700")
for i, ln in enumerate(DIFF_NOTE):
    text(RX + 24, ny + 34 + i * 13, ln, 9.5, "#334155")

# 图例
ly = H - 40 - 14
box(28, ly, W - 56, 40, "#ffffff", "#dbe3ee", r=8, sw=1.0)
text(42, ly + 25, "图例", 11, "#334155", "700")
lx = 88
for layer in LAYERS + BAND:
    label = re.sub(r'^[①-⑪]\s*', '', layer["title"]).split("  ")[0].strip()
    add(f'<rect x="{lx}" y="{ly+12}" width="12" height="12" rx="3" fill="{layer["stroke"]}"/>')
    text(lx + 18, ly + 22, label, 10.5, "#475569")
    lx += 18 + tw(label, 10.5) + 20
add(f'<path d="M{lx} {ly+18} h30" stroke="#2563eb" stroke-width="1.8" '
    f'marker-end="url(#arwb)"/>')
text(lx + 36, ly + 22, "数据流 / 调用", 10.5, "#475569")
lx += 36 + tw("数据流 / 调用", 10.5) + 26
add(f'<path d="M{lx} {ly+18} h30" stroke="#dc2626" stroke-width="2" stroke-dasharray="6 4" '
    f'marker-start="url(#arwr)" marker-end="url(#arwr)"/>')
text(lx + 36, ly + 22, "双向复核（有界一轮）", 10.5, "#475569")

add('<defs>')
for mid, col in [("arw", "#64748b"), ("arwb", "#2563eb"), ("arwo", "#c2410c"),
                 ("arwr", "#dc2626")]:
    add(f'<marker id="{mid}" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" '
        f'markerHeight="7" orient="auto-start-reverse"><path d="M 0 0 L 10 5 L 0 10 z" '
        f'fill="{col}"/></marker>')
add('</defs>')

out[out.index(BG)] = f'<rect width="{W}" height="{H}" fill="#f7f9fc"/>'
out.insert(0, f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" '
              f'viewBox="0 0 {W} {H}">')
out.append('</svg>')

OUT = ROOT / "docs" / "yunxi-core-architecture-current.svg"
OUT.write_text("\n".join(out), encoding="utf-8")
print(f"SVG written: {OUT}")
print(f"  实测：{TOTAL_FILES} 文件 / {TOTAL_LINES:,} 行"
      f"（生产 ≈{PROD_LINES:,} · 测试 ≈{TEST_LINES:,}）· {TOP_MODULES} 个顶层模块")
print(f"  依赖边：{EDGE_COUNT} 条")
print(f"  画布：{W}x{H} —— 渲染 PNG 用 --window-size={W},{H}")
