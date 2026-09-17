#!/usr/bin/env python3
"""照原图重绘《yunxi-core v2 认知架构图》（用户提供的 2025-09 设计图）。

用途：**核对我的读图是否准确**。图上凡是我在低分辨率下不确定的地方都标 `⚠ 待核`。
渲染：
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless \
    --disable-gpu --hide-scrollbars --window-size=1720,1180 \
    --screenshot=docs/yunxi-core-v2-design-redraw.png \
    "file://$PWD/docs/yunxi-core-v2-design-redraw.svg"
"""
import html, pathlib

W, H = 1720, 1180
F = "'PingFang SC','Hiragino Sans GB','Microsoft YaHei',sans-serif"
M = "'SF Mono','Menlo',monospace"
out = []
def add(s): out.append(s)
def e(t): return html.escape(str(t), quote=True)
def tw(t, size, mono=False):
    return sum((0.62 if mono else (1.0 if ord(c) > 0x2E80 else 0.56)) * size for c in t)
def box(x, y, w, h, fill, stroke, r=7, sw=1.2, dash=None):
    d = f' stroke-dasharray="{dash}"' if dash else ''
    add(f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{r}" fill="{fill}" stroke="{stroke}" stroke-width="{sw}"{d}/>')
def T(x, y, t, size=11, fill="#1f2937", w="400", anchor="start", mono=False):
    add(f'<text x="{x}" y="{y}" font-family="{M if mono else F}" font-size="{size}" fill="{fill}" '
        f'font-weight="{w}" text-anchor="{anchor}">{e(t)}</text>')
def node(x, y, w, h, name, sub, fill, stroke, dash=None, ns=10.5, ss=8.5):
    box(x, y, w, h, fill, stroke, r=6, sw=1.1, dash=dash)
    if sub:
        T(x + w/2, y + 16, name, ns, "#111827", "700", "middle", mono=True)
        T(x + w/2, y + 28, sub, ss, "#4b5563", "400", "middle")
    else:
        T(x + w/2, y + h/2 + 4, name, ns, "#111827", "700", "middle", mono=True)
def biarrow(x1, y1, x2, y2, col="#64748b", sw=2.0):
    """双向箭头（原图里记忆层↔动机/表达/执行、状态转换↕能力层、支撑⇄外部能力都是这种）。"""
    add(f'<path d="M{x1} {y1} L{x2} {y2}" stroke="{col}" stroke-width="{sw}" fill="none" '
        f'marker-start="url(#arw)" marker-end="url(#arw)"/>')

def arrow(x1, y1, x2, y2, col="#64748b", sw=1.4, dash=None, mid="arw"):
    d = f' stroke-dasharray="{dash}"' if dash else ''
    add(f'<path d="M{x1} {y1} L{x2} {y2}" stroke="{col}" stroke-width="{sw}" fill="none"{d} marker-end="url(#{mid})"/>')

add(f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}">')
add(f'<defs>')
for mid, col in [("arw","#64748b"),("arwb","#2563eb"),("arwo","#c2410c"),("arwr","#dc2626")]:
    add(f'<marker id="{mid}" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" '
        f'orient="auto-start-reverse"><path d="M 0 0 L 10 5 L 0 10 z" fill="{col}"/></marker>')
add('</defs>')
add(f'<rect width="{W}" height="{H}" fill="#f7f9fc"/>')

T(28, 42, "yunxi-core v2 认知架构图（照原图重绘 · 供核对）", 25, "#0f172a", "800")
T(30, 66, "目标：让每一次经历都能改变未来的行为，从「模拟人脑结构」走向「模拟一个持续变化的心智」。", 12, "#64748b")
T(W - 28, 42, "原图落款 2025-09", 12, "#94a3b8", "600", "end")
add(f'<line x1="28" y1="80" x2="{W-28}" y2="80" stroke="#dbe3ee" stroke-width="1.4"/>')

# ── 外部世界 / 适配器 ──
box(28, 94, 1092, 86, "#eef2f7", "#94a3b8", r=10)
T(44, 120, "外部世界", 14, "#334155", "700"); T(44, 138, "用户 · 平台 · 工具 · 环境", 10.5, "#64748b")
box(150, 106, 610, 62, "#e3eaf5", "#7d93b2", r=8)
T(164, 126, "适配器（Ports / Driver / Channel）", 11, "#334155", "600")
for i, n in enumerate(["ports", "driver", "channel"]):
    node(168 + i*126, 132, 116, 28, n, "", "#ffffff", "#7d93b2")
arrow(768, 137, 806, 137)
box(812, 106, 292, 62, "#e6eefb", "#6f8fc9", r=8)
T(826, 126, "外部平台", 11, "#334155", "600")
for i, n in enumerate(["QQ / 信息", "工具 / API"]):
    node(826 + i*140, 132, 130, 28, n, "", "#ffffff", "#6f8fc9", ns=9.5)
arrow(566, 180, 566, 204, "#2563eb", 1.8, mid="arwb"); T(574, 196, "事件 / 消息", 10, "#2563eb", "600")
arrow(1000, 204, 1000, 180, "#c2410c", 1.8, mid="arwo"); T(1008, 196, "输出 / 行动", 10, "#c2410c", "600")

# ── 核心大框 ──
CY0, CY1 = 214, 1006
CORE_AT = len(out)
X, WID = 70, 1040

# ① 感知 & 解释层
box(X, 250, 400, 160, "#f5f0fd", "#b39ddb", r=9, sw=1.3)
T(X+12, 270, "感知 & 解释层（Perception）", 12.5, "#5b21b6", "700")
node(X+16, 296, 76, 46, "event", "事件", "#fff", "#b39ddb")
node(X+112, 296, 76, 46, "intent", "意图识别", "#fff", "#b39ddb")
node(X+208, 296, 76, 46, "attention", "注意力", "#fff", "#b39ddb")
node(X+304, 296, 84, 46, "channel", "频道/上下文\n（含话题）", "#fff", "#b39ddb", dash="6 4", ns=9.5)
for a in (X+92, X+188, X+284): arrow(a, 319, a+20, 319)
T(X+346, 372, "channel 是虚线框（原图如此）", 8.5, "#94a3b8", "400", "middle")
arrow(X+450, 330, X+462, 330)

# ② 认知状态层
box(X+468, 250, 300, 160, "#eef3fc", "#90a4ae", r=9, sw=1.3)
T(X+480, 270, "认知状态层（Cognitive State）", 12.5, "#1e40af", "700")
box(X+482, 282, 272, 112, "#e2ebf9", "#7d93b2", r=7, sw=1.4)
T(X+618, 302, "cognitive_state", 11.5, "#111827", "700", "middle", mono=True)
T(X+618, 316, "统一的认知状态", 9, "#4b5563", "400", "middle")
for i, (n, s) in enumerate([("情绪","Affect"),("关系","Relation"),("注意","Attention")]):
    node(X+490+i*86, 326, 78, 32, n, s, "#fff", "#7d93b2", ns=9.5, ss=8)
node(X+490, 364, 164, 26, "工作记忆", "Working Memory", "#fff", "#7d93b2", ns=9.5, ss=7.5)
node(X+664, 364, 78, 26, "……", "", "#fff", "#7d93b2", dash="5 3")
arrow(X+768, 330, X+780, 330)

# ③ 预测与世界模型
box(X+786, 250, 254, 160, "#e9f6f4", "#80cbc4", r=9, sw=1.3)
T(X+798, 270, "预测与世界模型", 12.5, "#0f766e", "700")
node(X+800, 280, 100, 34, "world_model", "世界模型", "#fff", "#80cbc4", ns=9.5)
node(X+930, 280, 100, 34, "expectation", "预期", "#fff", "#80cbc4", ns=9.5)
arrow(X+900, 297, X+930, 297)
node(X+800, 336, 100, 34, "prediction", "预测", "#fff", "#80cbc4", ns=9.5)
arrow(X+850, 314, X+850, 336)
node(X+930, 336, 100, 40, "prediction_error", "预测误差", "#fdeef2", "#e57373", ns=9)
T(X+980, 388, "（事实化）", 9, "#b91c1c", "700", "middle")
arrow(X+950, 314, X+950, 336, "#94a3b8", 1.3, dash="5 3")
arrow(X+900, 353, X+930, 353, "#94a3b8", 1.3, dash="5 3")

arrow(X+215, 410, X+215, 432)
arrow(X+520, 410, X+520, 432)

YB, HB = 626, 150

# ④ 记忆系统
box(X, 432, 720, 168, "#fdf7e6", "#e0c97f", r=9, sw=1.3)
T(X+12, 452, "记忆系统（Memory）", 12.5, "#a16207", "700")
mem = [("memory_trace","痕迹\n（短期）"),("encoding","编码"),("promotion","升格"),
       ("consolidation","归纳"),("long_term_memory","长期记忆"),("decay & reinforcement","衰减 / 强化")]
for i, (n, s) in enumerate(mem):
    node(X+16+i*116, 462, 104, 46, n, s, "#fff", "#e0c97f", ns=9)
    if i: arrow(X+16+i*116-12, 485, X+16+i*116, 485, dash="5 3" if i == 1 else None)
arrow(X+620, 508, X+620, 524)
box(X+16, 524, 680, 62, "#fdfbf2", "#e8d9a8", r=6, sw=1.0, dash="6 4")
T(X+356, 544, "反思节拍（Reflection Tick）", 11, "#a16207", "700", "middle")
T(X+356, 562, "结算痕迹 · 判断升格 · 归纳重组 · 更新记忆", 9.5, "#78350f", "400", "middle")
arrow(X+760, 480, X+772, 480)

# ⑤ 状态转换 / 归纳器
box(X+786, 432, 254, 168, "#f3e8fb", "#b39ddb", r=9, sw=1.3)
T(X+906, 458, "状态转换 / 归纳器", 12.5, "#6b21a8", "700", "middle")
node(X+800, 472, 226, 34, "state_transition", "", "#fff", "#b39ddb")
T(X+913, 528, "将预测误差转化为", 9.5, "#4b5563", "400", "middle")
T(X+913, 544, "各模块的状态变化", 9.5, "#4b5563", "400", "middle")
arrow(X+980, 376, X+980, 432)
T(X+986, 404, "触发状态更新", 9, "#475569", "600")

for bx in (X+88, X+304, X+580):
    biarrow(bx, 600, bx, YB)

# ⑥ 动机 / 表达 / 执行 / 能力 四栏
box(X, YB, 176, HB, "#eaf7f0", "#81c995", r=9, sw=1.3)
T(X+12, YB+20, "动机与目标层", 12, "#047857", "700")
node(X+14, YB+34, 66, 44, "goal", "目标", "#fff", "#81c995", ns=9.5)
node(X+96, YB+34, 72, 44, "open_loop", "未完成事项", "#fff", "#81c995", ns=8.5)
arrow(X+80, YB+56, X+96, YB+56)

box(X+192, YB, 224, HB, "#e9f5fc", "#4fc3f7", r=9, sw=1.3)
T(X+204, YB+20, "表达驱动层", 12, "#0369a1", "700")
node(X+200, YB+34, 106, 44, "expression_drive", "表达驱动力", "#fff", "#4fc3f7", ns=8.5)
node(X+318, YB+34, 86, 44, "impulse", "冲动", "#fff", "#4fc3f7", ns=9.5)
arrow(X+306, YB+56, X+318, YB+56)

box(X+432, YB, 292, HB, "#fdeef2", "#f48fb1", r=9, sw=1.3)
T(X+444, YB+20, "执行层（Executive）", 12, "#be123c", "700")
node(X+440, YB+40, 92, 44, "executive", "决策", "#fff", "#f48fb1", ns=9.5)
box(X+544, YB+34, 172, 74, "#fdf3f6", "#f8bbd0", r=6, sw=1.0, dash="5 3")
T(X+630, YB+48, "决策结果", 9.5, "#be123c", "700", "middle")
for i, (n, s) in enumerate([("speak","说话"),("wait","等待"),("silence","沉默")]):
    node(X+550+i*54, YB+56, 48, 40, n, s, "#fff", "#f48fb1", ns=8.5, ss=8)
arrow(X+532, YB+62, X+544, YB+62)

box(X+756, YB, 284, HB, "#eceff4", "#90a4ae", r=9, sw=1.3)
T(X+768, YB+20, "能力层", 12, "#334155", "700")
node(X+762, YB+40, 124, 44, "model", "大模型（LLM）", "#fff", "#90a4ae", ns=9.5)
node(X+900, YB+40, 128, 44, "action", "行动", "#fff", "#90a4ae", ns=9.5)
arrow(X+886, YB+62, X+900, YB+62)

biarrow(X+913, 600, X+913, YB)

arrow(X+176, YB+56, X+192, YB+56)
arrow(X+416, YB+56, X+432, YB+56)
arrow(X+724, YB+56, X+756, YB+56)

# ⑦ 运行时
box(X, 792, 1040, 52, "#e8f6f8", "#4dd0e1", r=9, sw=1.4)
T(X+520, 814, "运行时（Runtime）", 12.5, "#0e7490", "700", "middle")
T(X+520, 832, "节拍调度 · 事件队列 · 反思触发 · 资源管理", 10, "#155e75", "400", "middle")

arrow(X+578, 776, X+578, 792)
arrow(X+890, 776, X+890, 792)

# ⑧ 支撑模块
box(X, 858, 400, 76, "#eef2f7", "#94a3b8", r=9, sw=1.3)
T(X+12, 878, "支撑模块（基础设施）", 12, "#334155", "700")
for i, (n, s) in enumerate([("ports","接口定义"),("driver","平台适配"),("channel","消息通道")]):
    node(X+16+i*128, 886, 118, 38, n, s, "#fff", "#94a3b8", ns=9.5)
arrow(X+412, 896, X+452, 896, "#64748b", 1.6)
arrow(X+452, 916, X+412, 916, "#64748b", 1.6)
box(X+468, 858, 572, 76, "#ffffff", "#cbd5e1", r=9, sw=1.2, dash="6 4")
T(X+480, 878, "外部能力", 12, "#334155", "700")
for i, n in enumerate(["QQ / IM", "搜索 / 工具", "数据库", "……"]):
    node(X+480+i*136, 886, 128, 38, n, "", "#eef2f7", "#cbd5e1", ns=9.5)

CORE1 = 946
core_bg = [
    f'<rect x="28" y="{CY0}" width="1092" height="{CORE1-CY0}" rx="12" fill="#ffffff" stroke="#475569" stroke-width="1.8"/>',
    f'<text x="44" y="{CY0+28}" font-family="{F}" font-size="17" fill="#0f172a" font-weight="800">yunxi-core（认知核心）</text>',
]
out[CORE_AT:CORE_AT] = core_bg

# ── 右列：依赖图 + 建议 ──
RX, RW = 1136, 556
box(RX, 94, RW, 468, "#ffffff", "#cbd5e1", r=10, sw=1.3)
T(RX+14, 118, "模块依赖图（单向依赖）", 14, "#0f172a", "700")
rows = [
    ("ports → driver → channel", None, "#64748b"),
    ("event → intent → attention → channel", None, "#7c3aed"),
    ("cognitive_state", "(affect / relation / attention / working_memory)", "#1e40af"),
    ("world_model → expectation → prediction", "prediction_error", "#0f766e"),
    ("memory_trace → encoding → promotion", "consolidation → long_term_memory → decay", "#a16207"),
    ("state_transition", None, "#6b21a8"),
    ("goal → open_loop", None, "#047857"),
    ("expression_drive → impulse", None, "#0369a1"),
    ("executive → （speak / wait / silence）", None, "#be123c"),
    ("model → action", None, "#334155"),
    ("runtime", None, "#0e7490"),
]
yy = 140
for main, sub, col in rows:
    T(RX+18, yy, main, 10.5, col, "600", mono=True)
    if sub:
        T(RX+18, yy+14, sub, 10, "#64748b", "400", mono=True)
        yy += 34
    else:
        yy += 24

box(RX, 574, RW, 490, "#fff7f7", "#f0a3a3", r=10, sw=1.4)
T(RX+14, 598, "删除 / 合并建议（原图右下）", 14, "#b91c1c", "700")
def blk(x, y, w, title, color, items):
    h = 28 + len(items)*18
    box(x, y, w, h, "#ffffff", "#e5b4b4", r=8, sw=1.0)
    T(x+10, y+18, title, 11.5, color, "700")
    for i, it in enumerate(items):
        T(x+10, y+34+i*18, "· "+it, 9.5, "#334155")
    return h
h1 = blk(RX+14, 610, RW-28, "建议删除（无调用 / 被取代 / 无语义）", "#b91c1c", [
    "planner（非通用 CPU）", "proactive（改为事件源并入表达/目标）", "arbiter（并入 executive 决策）",
    "working_state（并入 cognitive_state）", "independent ExpectationTracker（合并）", "PendingOutgoing（合并到 delivery）",
    "AttentionBudget（已无用）", "executive::confidence（暂无明确语义）", "HardPriority（暂无明确语义）",
    "ExecutiveTierDecision（暂无明确语义）", "CognitiveBudget（暂无明确语义）", "consistency（暂无明确语义）",
])
h2 = blk(RX+14, 610+h1+8, RW-28, "建议保留 / 接上", "#0f766e", [
    "detect_conflict（接入冲突决策）", "resolve_conflict（接入冲突决策）", "expire_expectations（接入预期到期）",
    "conversation（作为领域上下文）", "mind（作为顶层编排 / 门面）", "intent（保留在感知 / 解释边界）",
    "ports / driver / channel（保留）",
])
blk(RX+14, 610+h1+h2+16, RW-28, "其他注意点", "#1d4ed8", [
    "不新增 Thought / Self Model / Sleep 模块（先保证证据归集）",
    "所有状态变化通过 StateChange / StateReducer 统一处理",
    "Memory Consolidation 只在需要时调用 LLM",
    "Expression 采用：Drive → Impulse → Executive → Decision",
])

# 图例
T(30, 1000, "图例：信息/关系（单向）· 触发/时序 · 可造/可计算 · 核心处理 · 认知状态 · 记忆系统 · 执行/表达 · 基础支撑"
            "　　虚线框 = 原图中的虚线（channel / 反思节拍 / 决策结果 / 外部能力）"
            "　　（原图另有「触发状态更新」标签在 prediction_error → 状态转换/归纳器 那根箭头上）", 10, "#94a3b8")
add('</svg>')

ROOT = pathlib.Path(__file__).resolve().parent.parent
OUT = ROOT / 'docs' / 'yunxi-core-v2-design-redraw.svg'
open(OUT, 'w', encoding='utf-8').write('\n'.join(out))
print(f"SVG written: {OUT}")
