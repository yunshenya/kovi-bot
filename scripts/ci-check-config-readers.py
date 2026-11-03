#!/usr/bin/env python3
"""配置字段的"有引用 ≠ 有消费者"门禁。

为什么需要它
============

2026-09-16 的评审点名过一批配置键：schema 里有、文档里有、模板里有，**全仓没有任何
消费者**——改它不生效，还不会有任何东西变红。A12 只修掉两个，其余留到今天；而
`ci-check-wired.sh` 只扫 `yunxi-core/src` 的公开面，`config/` 不在它的范围内。

判据（三层，看的是"有没有代码真的读它"，不是字符串出现次数）：

1. `ok`：读它的访问器（`pub` / `pub(crate)` 的 `fn X(&self)`，函数体里出现
   `self.<字段>`）在 `config/` 之外被调用；
2. `internal`：没有外部调用者，但 `config/` 内部读过它（投影/合并/启动检查/校验）。
   这些是**活的**——启动检查读一个字段就是真消费，只是不外露；
3. `dead`：一次都没被读过，必须登记在 `scripts/config-reader-baseline.txt` 里，
   否则门禁失败。基线只减不增：真去掉了键，就从基线里删掉它。

为什么不能只比"字段名 == 访问器名"：`server_config.api_key` 的访问器全仓没人调，
真正读它的是同一个 `impl` 里的 `resolved_api_key()`——按名字判会把它误报成死配置，
而一个会误报的门禁最后一定会被关掉。

用法
====

    scripts/ci-check-config-readers.py              # 检查（有问题退出码 1）
    scripts/ci-check-config-readers.py --list       # 打印三层分类，不判定
    scripts/ci-check-config-readers.py --update     # 用当前 dead 集合重写基线
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
CONFIG_DIR = REPO_ROOT / "plugins" / "model" / "src" / "config"
SCAN_ROOTS = [
    REPO_ROOT / "plugins" / "model" / "src",
    REPO_ROOT / "crates",
    REPO_ROOT / "apps",
]
BASELINE = REPO_ROOT / "scripts" / "config-reader-baseline.txt"

# 配置结构体：`pub struct <名字>Config {`。只看这些块里的字段——`config/mod.rs` 里
# 还有若干与配置无关的结构体，按缩进扫字段会把它们一起卷进来（那是假阳性）。
STRUCT_RE = re.compile(
    r"pub struct (?P<struct>[A-Za-z0-9_]*Config)\s*\{(?P<body>.*?)\n\}", re.S
)
# 结构体字段声明：四空格缩进 + `名字:`。
FIELD_RE = re.compile(r"^    (?P<name>[a-z][a-z0-9_]*):", re.M)
# 访问器声明：`pub fn name(&self)` / `pub(crate) fn` / `pub const fn`。
# 也接受 `&self` 之后还有参数的形式（`pub fn may_call_for(&self, motive: …) -> bool`）
# ——漏掉这类签名会把**活键**判成死键，那是会误删的假阳性。
# `pub(crate)` 同样算：`reception_params` 就是 crate 内访问器，产品代码在
# `proactive_reception.rs` 调用它。只认 `pub fn` 会把这个活键报成没人读。
ACCESSOR_RE = re.compile(
    r"pub(?:\([^)]+\))? (?:const )?fn (?P<name>[a-z][a-z0-9_]*)\s*\(\s*&self\s*(?:,[^)]*)?\)[^{]*\{"
)


def config_files() -> list[Path]:
    return sorted(path for path in CONFIG_DIR.rglob("*.rs") if path.is_file())


def declared_fields() -> dict[str, str]:
    """字段名 → 声明它的文件（相对仓库根）；只收 `*Config` 结构体里的字段。"""
    fields: dict[str, str] = {}
    for path in config_files():
        text = path.read_text(encoding="utf-8")
        for struct in STRUCT_RE.finditer(text):
            for match in FIELD_RE.finditer(struct.group("body")):
                fields.setdefault(match.group("name"), str(path.relative_to(REPO_ROOT)))
    return fields


def accessor_body_reads() -> dict[str, set[str]]:
    """访问器名 → 它读过的字段集合（扫函数体里的 `self.<字段>`）。

    只做轻量切分：从 `pub` / `pub(crate)` 的 `fn NAME(&self)` 到下一个四空格缩进的 `}`。配置里
    的访问器都是一行到几行的取值函数，这个近似足够稳；真正的类型检查由编译器负责，
    这个脚本只回答"有没有人读它"。
    """
    reads: dict[str, set[str]] = {}
    header = ACCESSOR_RE
    for path in config_files():
        text = path.read_text(encoding="utf-8")
        for match in header.finditer(text):
            # 函数体：从 `{` 起，到下一个 `\n    }`（四空格缩进的闭合）为止。
            start = match.end()
            end = text.find("\n    }", start)
            body = text[start:end if end != -1 else len(text)]
            reads.setdefault(match.group("name"), set()).update(
                re.findall(r"self\.([a-z][a-z0-9_]*)", body)
            )
    return reads


def scan_consumers(names: set[str]) -> dict[str, list[str]]:
    """访问器名 → 调用了它的文件（相对仓库根，已排除 config/ 自身）。"""
    if not names:
        return {}
    pattern = re.compile(
        r"\b(?P<name>" + "|".join(sorted(map(re.escape, names))) + r")\s*\("
    )
    hits: dict[str, list[str]] = {name: [] for name in names}
    for root in SCAN_ROOTS:
        if not root.is_dir():
            continue
        for path in sorted(root.rglob("*.rs")):
            if CONFIG_DIR in path.parents:
                continue
            try:
                text = path.read_text(encoding="utf-8")
            except OSError:
                continue
            for match in pattern.finditer(text):
                hits[match.group("name")].append(str(path.relative_to(REPO_ROOT)))
    return hits


def internal_reads() -> set[str]:
    """`config/` 内部被 `self.<字段>` 读过（或访问器读过）的字段集合。"""
    read: set[str] = set()
    for path in config_files():
        text = path.read_text(encoding="utf-8")
        read.update(re.findall(r"self\.([a-z][a-z0-9_]*)", text))
    return read


def classify() -> tuple[list[str], list[str], list[str]]:
    """返回 (dead, internal_only, ok)，每项是 `字段名 (文件)`。

    `ok` 的判据是**产品侧有消费者**：读它的访问器在 `config/` 之外被调用。
    `internal_only` 是"只在 config/ 层里被读"——`validate()` 里的范围检查、投影到
    Core、测试断言都算这一类。它们**不等于生效**（一个只有范围校验的键，改了也不会
    改变行为），所以门禁把它们与 `dead` 一同要求登记进基线，只是分开列，方便将来
    逐个判定是"投影到 Core"还是"真没人用"。
    """
    fields = declared_fields()
    reads = accessor_body_reads()
    consumers = scan_consumers(set(reads))
    internal = internal_reads()

    dead: list[str] = []
    internal_only: list[str] = []
    ok: list[str] = []
    for name, source in sorted(fields.items()):
        # 有外部调用者的访问器读到了它 → 活的（`api_key` 这类由 `resolved_api_key`
        # 间接读的字段靠这一步救回来）。
        externally_read = any(
            consumers.get(accessor)
            for accessor, fields_read in reads.items()
            if name in fields_read
        )
        if externally_read:
            ok.append(f"{name} ({source})")
        elif name in internal:
            internal_only.append(f"{name} ({source})")
        else:
            dead.append(f"{name} ({source})")
    return dead, internal_only, ok


def read_baseline() -> set[str]:
    if not BASELINE.exists():
        return set()
    entries: set[str] = set()
    for line in BASELINE.read_text(encoding="utf-8").splitlines():
        line = line.split("#", 1)[0].strip()
        if line:
            entries.add(line)
    return entries


def write_baseline(dead: list[str]) -> None:
    BASELINE.write_text(
        "# 零读者的配置字段（`scripts/ci-check-config-readers.py` 的基线）。\n"
        "# 只减不增：新增一条 = 新加了一个配了不生效的键，门禁会红。\n"
        "# 去掉一个键之后，把它从本文件删掉。\n"
        + "".join(f"{entry}\n" for entry in dead),
        encoding="utf-8",
    )


def main(argv: list[str]) -> int:
    dead, internal_only, ok = classify()

    if "--list" in argv:
        for label, entries in (
            ("dead（零读者）", dead),
            ("internal（只在 config/ 内被用）", internal_only),
            ("ok（config/ 之外有消费者）", ok),
        ):
            print(f"\n== {label}：{len(entries)} 条")
            for entry in entries:
                print(f"   {entry}")
        return 0

    if "--update" in argv:
        entries = sorted(set(dead) | set(internal_only))
        write_baseline(entries)
        print(
            f"基线已写入 {BASELINE.relative_to(REPO_ROOT)}：{len(entries)} 条"
            f"（dead {len(dead)} + internal {len(internal_only)}）"
        )
        return 0

    baseline = read_baseline()
    # 基线与判定都覆盖两类：dead（没人读）与 internal（只在 config/ 内被读）。
    current = set(dead) | set(internal_only)
    new = sorted(current - baseline)
    fixed = sorted(baseline - current)

    if new:
        print("新增了产品侧无消费者的配置键（配了不生效，且不会有别的东西变红）：")
        for entry in new:
            print(f"   {entry}")
        print("要么接上消费者，要么删掉这个键（连同两份 toml 里的键）；")
        print("确实要保留就先说明理由，再写进基线。")
        return 1
    if fixed:
        print("基线里这些键已经有产品侧消费者了（或在本次改动里被删掉）：")
        for entry in fixed:
            print(f"   {entry}")
        print("请跑 scripts/ci-check-config-readers.py --update 收紧基线。")
        return 1
    print(
        f"配置字段读者检查通过（基线内 {len(current)} 条：dead {len(dead)} + internal "
        f"{len(internal_only)}；有消费者 {len(ok)} 条）"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
