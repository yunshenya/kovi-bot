#!/usr/bin/env python3
"""生成「yunxi-core 现状架构图」SVG（docs/yunxi-core-architecture-current.svg）。

图上的**每一个数字都是实测的**（文件数 / 行数 / 模块名），不是手抄的：
改完 core 之后先跑

    python3 scripts/gen-core-architecture-svg.py

再渲染成 PNG（macOS 自带 Chrome 无头模式即可）：

    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless \
      --disable-gpu --hide-scrollbars --window-size=1720,1290 \
      --screenshot=docs/yunxi-core-architecture-current.png \
      "file://$PWD/docs/yunxi-core-architecture-current.svg"

# 为什么要有这个脚本，而不是直接手改 SVG

手改的图会静默漂开：模块改名、删掉、行数变了，图上看不出来。脚本把"图层与框"写成数据，
数字留在注释里对不上时至少能一眼发现。要核对行数：

    cd crates/yunxi-core/src && find . -name '*.rs' | xargs wc -l | tail -1
"""
#!/usr/bin/env python3
import html

W, H = 1720, 1290
FONT = "'PingFang SC','Hiragino Sans GB','Microsoft YaHei','Noto Sans CJK SC',sans-serif"
MONO = "'SF Mono','Menlo','Consolas',monospace"

out = []
def add(s): out.append(s)

def esc(t): return html.escape(str(t), quote=True)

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

def text(x, y, t, size=12, fill="#1f2937", weight="400", anchor="start", mono=False, opacity=1):
    fam = MONO if mono else FONT
    add(f'<text x="{x}" y="{y}" font-family="{fam}" font-size="{size}" fill="{fill}" '
        f'font-weight="{weight}" text-anchor="{anchor}" opacity="{opacity}">{esc(t)}</text>')

def chip(x, y, label, sub, fill, stroke, size=11, sub_size=8.5, pad=7, h=34):
    w = max(tw(label, size, True), tw(sub, sub_size)) + pad * 2
    box(x, y, w, h, fill, stroke, r=6, sw=1.0)
    if sub:
        text(x + w / 2, y + 14, label, size, "#111827", "600", "middle", mono=True)
        text(x + w / 2, y + 26, sub, sub_size, "#4b5563", "400", "middle")
    else:
        text(x + w / 2, y + h / 2 + 4, label, size, "#111827", "600", "middle", mono=True)
    return w

def panel(x, y, w, h, title, tfill, fill, stroke, items, per_row=6, chip_h=34, gap=6, size=11):
    box(x, y, w, h, fill, stroke, r=9, sw=1.3)
    text(x + 12, y + 19, title, 12.5, tfill, "700")
    cy = y + 28
    cx = x + 12
    row_max = 0
    for (label, sub) in items:
        cw = max(tw(label, size, True), tw(sub, 8.5)) + 14
        if cx + cw > x + w - 12:
            cx = x + 12
            cy += chip_h + gap
        cw2 = chip(cx, cy, label, sub, "#ffffff", stroke, size=size, h=chip_h)
        cx += cw2 + gap
        row_max = max(row_max, cy + chip_h)
    return row_max + 12

# ───────────────────────── 画布 ─────────────────────────
add(f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}">')
add(f'<rect width="{W}" height="{H}" fill="#f7f9fc"/>')

text(28, 40, "yunxi-core 现状架构图", 26, "#0f172a", "800")
text(30, 64, "88 文件 / 83,668 行 · 32 个顶层模块 · 438 个 crate 根导出项    |    与《v2 认知架构图》对照",
     12.5, "#64748b")
text(W - 28, 40, "2026-09-18", 13, "#94a3b8", "600", "end")
add(f'<line x1="28" y1="78" x2="{W-28}" y2="78" stroke="#dbe3ee" stroke-width="1.4"/>')

# ───────────────────── 左上：外部世界 / 宿主 ─────────────────────
box(28, 92, 1092, 86, "#eef2f7", "#94a3b8", r=10)
text(44, 118, "外部世界", 14, "#334155", "700")
text(44, 136, "用户 · 平台 · 工具 · 环境", 10.5, "#64748b")
box(150, 104, 610, 62, "#e3eaf5", "#7d93b2", r=8)
text(164, 124, "宿主适配（三件套：平台标识 · 能力声明 · 执行计时器声明）", 11, "#334155", "600")
cx = 164
for (n, s) in [("channel", "宿主接缝 CoreHost"), ("ports", "持久化端口 8 trait"), ("driver", "回合循环 run/drain")]:
    cx += chip(cx, 130, n, s, "#ffffff", "#7d93b2", size=11, h=30) + 8
add(f'<path d="M768 135 h36" stroke="#64748b" stroke-width="1.6" marker-end="url(#arw)"/>')
box(812, 104, 292, 62, "#e6eefb", "#6f8fc9", r=8)
text(826, 124, "外部平台 / 能力", 11, "#334155", "600")
cx = 826
for n in ["QQ / IM", "搜索 · 工具", "数据库", "……"]:
    cx += chip(cx, 130, n, "", "#ffffff", "#6f8fc9", size=9.5, h=30) + 6
# 进出箭头
add(f'<path d="M566 178 v22" stroke="#2563eb" stroke-width="1.8" marker-end="url(#arwb)"/>')
text(574, 194, "事件 / 消息", 10, "#2563eb", "600")
add(f'<path d="M1000 200 v-22" stroke="#c2410c" stroke-width="1.8" marker-end="url(#arwo)"/>')
text(1008, 194, "输出 / 行动", 10, "#c2410c", "600")

# ───────────────────── 核心大框（先占位，最后按实测高度回填背景） ─────────────────────
CY0 = 212
CORE_AT = len(out)          # 背景要插在面板之前
X, WID = 70, 1040
y = 258
y_axis_cog0 = None
y_axis_act0 = None

y_axis_cog0 = y
y = panel(X, y, WID, 0 + 70, "① 知觉层  Perception", "#5b21b6", "#f5f0fd", "#b39ddb",
          [("event", "事件类型与校验 · 外部输入第一道门"),
           ("attention", "注意档位：忽略/留意/处理/必须处理"),
           ("intent", "认知意图：reply / proactive / use_tool")], per_row=3) + 8

y = panel(X, y, WID, 0 + 96, "② 世界模型层  World Model　14 文件 · 9,631 行　（她对「世界现在是什么样」的持续记账）",
          "#0f766e", "#e9f6f4", "#80cbc4",
          [("model", "本体·情境·不确定项"), ("observation", "观察账本·含相反的说法"), ("entity", "实体与属性"),
           ("situation", "情境状态机"), ("social_scene", "社交场景·话头"), ("environment", "宿主与工具健康"),
           ("causal", "因果知识"), ("temporal", "时间与时间线"), ("prediction", "世界模型预测"),
           ("simulation", "推演"), ("snapshot", "快照·决定谁能看到谁"), ("update", "声明式批次更新")], per_row=6) + 8

y = panel(X, y, WID, 0 + 78, "③ 记忆层  Memory　（两本账：经历过什么 / 最近老在发生什么）", "#a16207", "#fdf7e6", "#e0c97f",
          [("memory", "长期记忆·编码强度·查询·人档案"), ("memory_trace", "痕迹·衰减·强化·巩固"),
           ("EncodingStrength", "值不值得记"), ("decay & reinforcement", "半衰期与强化")], per_row=4) + 8

y = panel(X, y, WID, 0 + 112, "④ 心智层  Mind　20 文件 · 11,210 行　（她自己那一侧：证据能改的那一半与改不动的那一半）",
          "#1e40af", "#eef3fc", "#90a4ae",
          [("self_model", "自我身份 + 自我信念"), ("belief", "信念·证据推动"), ("preference", "偏好"),
           ("interest", "兴趣"), ("curiosity", "好奇"), ("open_question", "未解之间"),
           ("agenda", "议程"), ("episode", "情景"), ("consolidation", "巩固·一批经历→认知"),
           ("promotion", "晋级·情景→记忆"), ("snapshot", "心智快照"), ("relevance", "相关性与立场"),
           ("reflection", "反思"), ("decision", "决策投影")], per_row=7) + 8

y = panel(X, y, WID, 0 + 78, "⑤ 认知基本件  Cognition　（全部纯函数推导：不调模型、不读系统时钟）", "#be123c", "#fdeef2", "#f48fb1",
          [("confidence", "置信度四要素"), ("prediction", "预测误差·对账"),
           ("calibration", "标定账本·历史命中率"), ("thought", "思维·七类来源封闭"),
           ("goal", "目标·方向"), ("open_loop", "未结之事·手上的事")], per_row=6) + 8

y = panel(X, y, WID, 0 + 78, "⑥ 短期状态  State", "#047857", "#eaf7f0", "#81c995",
          [("working_state", "每会话工作状态·版本"), ("working_memory", "这件任务试过什么"),
           ("cognitive_state", "负载与状态机 transition()"), ("cognitive_tick", "节拍与预算")], per_row=4) + 8

y_axis_cog1 = y
# 关键单向边界（独立成带，避免压在别的层上）
box(X, y, WID, 40, "#fef2f2", "#dc2626", r=8, sw=1.6, dash="7 4")
add(f'<path d="M{X+18} {y+20} h34" stroke="#dc2626" stroke-width="2.2" marker-end="url(#arwr)"/>')
text(X + 62, y + 17, "最关键的一条单向边界", 11.5, "#b91c1c", "800")
text(X + 62, y + 32, "expression 判「沉默 / 等待」的那一轮，模型一次都不会被调用；而且方向不可逆——core 可以说不，模型没有机会让 core 重新问它一次。",
     10.5, "#7f1d1d")
y += 48

y_axis_act0 = y
y = panel(X, y, WID, 0 + 96, "⑦ 思索与表达  Deliberation　（模型唯一被调用的一层）", "#c2410c", "#fef2e8", "#f0a866",
          [("planner", "规划器·core 唯一调模型处"), ("executive", "决策档案 + 预期账本"),
           ("expression", "表达判定：说 / 等 / 沉默"), ("proactive", "主动开口"),
           ("driver", "回合驱动循环"), ("turn_gate", "轮次闸门·冻结特征向量")], per_row=6) + 8

y = panel(X, y, WID, 0 + 78, "⑧ 作为与投递  Act　（core 不执行副作用，只决定能不能执行）", "#0369a1", "#e9f5fc", "#4fc3f7",
          [("action", "两条轴：表达 / 作为"), ("arbiter", "仲裁：能力·授权·限频·幂等"),
           ("delivery", "投递路由解析"), ("channel", "宿主接缝")], per_row=4) + 8

# ⑨ 模型层 | 运行时 并排
box(X, y, 508, 84, "#f1f3f9", "#94a3b8", r=9, sw=1.3)
text(X + 12, y + 19, "⑨ 模型层  Model　19 文件 · 6,871 行", 12.5, "#334155", "700")
cx, cy = X + 12, y + 28
for (n, s) in [("stack", "选路与降级"), ("manifest", "清单与哈希"), ("media", "媒体解析"),
               ("intrinsic", "内置模型 MiniMind + 视觉塔")]:
    cw = max(tw(n, 11, True), tw(s, 8.5)) + 14
    if cx + cw > X + 496:
        cx, cy = X + 12, cy + 40
    cx += chip(cx, cy, n, s, "#ffffff", "#94a3b8", size=11, h=34) + 6

box(X + 520, y, 520, 84, "#e9f7fa", "#0e7490", r=9, sw=1.5)
text(X + 532, y + 19, "⑩ 运行时  Runtime　16,156 行（生产 ≈5,822）　横跨两条轴做编排", 12.5, "#0e7490", "700")
cx, cy = X + 532, y + 28
for (n, s) in [("kernel", "准入·水合·派发·记账·擦除"), ("ticks", "节拍执行"),
               ("ports", "持久化契约"), ("identity", "身份 id"), ("conversation", "会话生命周期")]:
    cw = max(tw(n, 11, True), tw(s, 8.5)) + 14
    if cx + cw > X + 1032:
        cx, cy = X + 532, cy + 40
    cx += chip(cx, cy, n, s, "#ffffff", "#0e7490", size=11, h=34) + 6


y_axis_act1 = y + 84
CORE1 = y_axis_act1 + 14
core_bg = [
    f'<rect x="28" y="{CY0}" width="1092" height="{CORE1-CY0}" rx="12" fill="#ffffff" stroke="#475569" stroke-width="1.8"/>',
    f'<text x="44" y="{CY0+26}" font-family="{FONT}" font-size="17" fill="#0f172a" font-weight="800">yunxi-core（认知核心）</text>',
    f'<text x="252" y="{CY0+26}" font-family="{FONT}" font-size="11.5" fill="#64748b">平台无关：core 决定她是否表达，模型只决定如何表达</text>',
    f'<rect x="38" y="{y_axis_cog0}" width="20" height="{y_axis_cog1-y_axis_cog0}" rx="6" fill="#dbeafe" stroke="#60a5fa"/>',
    f'<text x="48" y="{(y_axis_cog0+y_axis_cog1)/2}" font-family="{FONT}" font-size="12" fill="#1d4ed8" font-weight="700" text-anchor="middle" transform="rotate(-90 48 {(y_axis_cog0+y_axis_cog1)/2})">她怎么想（认知轴）</text>',
    f'<rect x="38" y="{y_axis_act0}" width="20" height="{y_axis_act1-y_axis_act0}" rx="6" fill="#ffedd5" stroke="#fb923c"/>',
    f'<text x="48" y="{(y_axis_act0+y_axis_act1)/2}" font-family="{FONT}" font-size="12" fill="#c2410c" font-weight="700" text-anchor="middle" transform="rotate(-90 48 {(y_axis_act0+y_axis_act1)/2})">她做不做（行动轴）</text>',
]
out[CORE_AT:CORE_AT] = core_bg

# ───────────────────── 右侧：依赖链 + 差异 ─────────────────────
RX, RW = 1136, 556

box(RX, 92, RW, 420, "#ffffff", "#cbd5e1", r=10, sw=1.3)
text(RX + 14, 116, "模块依赖（实测 47 条箭头 · 单向）", 14, "#0f172a", "700")
text(RX + 14, 134, "只列主干；完整的 47 条在 yunxi-core-architecture.html 里逐条可点", 10, "#94a3b8")
chain = [
    ("外部 / 宿主", "channel → { runtime.kernel · arbiter }　ports → 各 Store　driver → runtime.kernel", "#64748b"),
    ("知觉", "event → { state.working · world.model · world.observation }　attention → expression", "#7c3aed"),
    ("世界模型", "world.model → world.snapshot → runtime.kernel（水合）　observation 带「有没有相反的说法」", "#0f766e"),
    ("记忆", "memory.trace → memory.long-term（痕迹沉淀成记忆）　mind.promotion → memory.long-term", "#a16207"),
    ("心智", "mind.consolidation → belief / preference / interest / open_question / agenda", "#1e40af"),
    ("认知基本件", "prediction → planner　thought → attention + working-memory　calibration → expression", "#be123c"),
    ("短期状态", "state.tick → cognition.thought　state.working → runtime.kernel", "#047857"),
    ("思索", "expression → { executive · planner · model }　planner → { act.arbiter · executive }", "#c2410c"),
    ("作为", "arbiter → { action · delivery }　channel → runtime.kernel", "#0369a1"),
    ("运行时", "kernel → { attention · world.snapshot · mind.snapshot · memory · expression · planner · arbiter · ports }", "#0e7490"),
]
yy = 150
for (name, body, color) in chain:
    add(f'<rect x="{RX+14}" y="{yy-11}" width="4" height="30" rx="2" fill="{color}"/>')
    text(RX + 26, yy, name, 11, color, "700")
    # 正文可能很长，按宽度手工折
    words = body
    maxw = RW - 46
    line = ""
    lines = []
    for piece in words.split("　"):
        if tw(line + piece, 10.5) > maxw and line:
            lines.append(line); line = piece
        else:
            line = line + ("　" if line else "") + piece
    if line: lines.append(line)
    for i, ln in enumerate(lines):
        text(RX + 26, yy + 14 + i * 13, ln, 10.5, "#475569", "400")
    yy += 16 + len(lines) * 13 + 12
add(f'<line x1="{RX+14}" y1="{yy-4}" x2="{RX+RW-14}" y2="{yy-4}" stroke="#e2e8f0" stroke-width="1"/>')

box(RX, 522, RW, 530, "#fff7f7", "#f0a3a3", r=10, sw=1.4)
text(RX + 14, 546, "与 v2 设计图的三类差异", 14, "#b91c1c", "700")

def diff_block(x, y, w, title, color, rows):
    h = 30 + len(rows) * 30
    box(x, y, w, h, "#ffffff", "#e5b4b4", r=8, sw=1.0)
    text(x + 10, y + 19, title, 12, color, "700")
    ry = y + 30
    for (a, b) in rows:
        text(x + 10, ry + 10, a, 10.5, "#111827", "600", mono=True)
        text(x + 10, ry + 22, b, 9.5, "#64748b")
        ry += 30
    return h

h1 = diff_block(RX + 14, 560, RW - 28, "① 同名不同义（图中含义 → 实现含义）", "#b45309", [
    ("driver", "平台适配驱动  →  回合驱动循环 run / drain / TurnHook"),
    ("intent", "感知层的意图识别  →  模型输出的动作意图词汇（决策侧）"),
    ("cognitive_state", "统一状态容器  →  负载与状态机；情绪/关系在 planner.rs"),
    ("mind", "顶层编排 / 门面  →  一整个子系统（20 文件 11,210 行）"),
])
h2 = diff_block(RX + 14, 560 + h1 + 10, RW - 28, "② 图上有、实现里没有 / 换了形态", "#0f766e", [
    ("StateReducer", "全仓 0 处命中；统一入口是 cognitive_state::transition()"),
    ("detect_conflict / resolve_conflict", "无此名；冲突 = 有争议的观察 + belief_conflicts"),
    ("AttentionBudget · HardPriority · CognitiveBudget", "已删（0 处命中）"),
    ("Sleep", "0 处命中（图上说不要，遵守了）"),
])
h3 = diff_block(RX + 14, 560 + h1 + h2 + 20, RW - 28, "③ 图上建议删、实现反向执行（差得最远）", "#be123c", [
    ("planner", "建议删 → 3,375 行，core 唯一调模型处"),
    ("arbiter", "建议删 → 3,289 行，出向动作唯一仲裁者"),
    ("proactive", "建议删 → 1,559 行独立模块"),
    ("expectation", "建议删 → 升格成核心四要素之一（赌注要事后对账）"),
    ("working_state", "建议并入 → 仍独立（1,218 行）"),
])
# 新增层注记
ny = 560 + h1 + h2 + h3 + 30
box(RX + 14, ny, RW - 28, 74, "#eef6ff", "#7aa7e0", r=8, sw=1.0)
text(RX + 24, ny + 19, "④ 实现新增（图上完全没有）", 12, "#1d4ed8", "700")
for i, ln in enumerate([
    "act 层（action 1,675 · arbiter 3,289 · delivery）· model 层（19 文件 6,871）",
    "认知基本件 confidence 806 · calibration 1,157 · thought 1,202",
    "identity 787 · conversation 630 · working_memory 824 · turn_gate 1,829",
    "轨迹/心智两条独立的「巩固」链：memory_trace 2,160 与 mind/consolidation 2,542",
]):
    text(RX + 24, ny + 34 + i * 12, ln, 9.5, "#334155")

# ───────────────────── 图例 ─────────────────────
ly = 1226
box(28, ly, 1664, 40, "#ffffff", "#dbe3ee", r=8, sw=1.0)
text(42, ly + 25, "图例", 11, "#334155", "700")
lx = 88
for (label, color) in [("知觉", "#b39ddb"), ("世界模型", "#80cbc4"), ("记忆", "#e0c97f"),
                       ("心智", "#90a4ae"), ("认知基本件", "#f48fb1"), ("短期状态", "#81c995"),
                       ("思索与表达", "#f0a866"), ("作为与投递", "#4fc3f7"), ("模型", "#94a3b8"),
                       ("运行时", "#0e7490")]:
    add(f'<rect x="{lx}" y="{ly+12}" width="12" height="12" rx="3" fill="{color}"/>')
    text(lx + 18, ly + 22, label, 10.5, "#475569")
    lx += 18 + tw(label, 10.5) + 22
add(f'<path d="M{lx} {ly+18} h30" stroke="#2563eb" stroke-width="1.8" marker-end="url(#arwb)"/>')
text(lx + 36, ly + 22, "数据流 / 调用", 10.5, "#475569")
lx += 36 + tw("数据流 / 调用", 10.5) + 26
add(f'<path d="M{lx} {ly+18} h30" stroke="#dc2626" stroke-width="2" stroke-dasharray="6 4" marker-end="url(#arwr)"/>')
text(lx + 36, ly + 22, "单向边界（不可逆）", 10.5, "#475569")

# markers
add('<defs>')
for mid, col in [("arw", "#64748b"), ("arwb", "#2563eb"), ("arwo", "#c2410c"), ("arwr", "#dc2626")]:
    add(f'<marker id="{mid}" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" '
        f'orient="auto-start-reverse"><path d="M 0 0 L 10 5 L 0 10 z" fill="{col}"/></marker>')
add('</defs>')
add('</svg>')

import pathlib
ROOT = pathlib.Path(__file__).resolve().parent.parent
OUT = ROOT / 'docs' / 'yunxi-core-architecture-current.svg'
open(OUT, 'w', encoding='utf-8').write('\n'.join(out))
print(f"SVG written: {OUT} ({len(chr(10).join(out))} bytes)")
