#!/usr/bin/env python3
"""核对 docs/ 的状态口径、链接与代码引用。

为什么需要这个脚本
==================

2026-09-20 盘点时的事实：`docs/` 下 102 份 markdown，状态信息散在五种写法里
（`**状态：**`、`**文档状态：**`、`> **历史归档（…）**`、正文首段、什么都没有），
能被机械读出来的只有 5 份。于是同一份文档在两个读者眼里可以是"现行契约"和
"三周前的废弃草案"；而 `yunxi-core-v2-design-vs-current.md` 说 V4～V10"已经落地"，
`yunxi-affordance-cognitive-io-v8.md` 自己说"29 条 DoD 里 16 条缺失"——两份都在
同一个目录里，没有东西会因此变红。

同时，源码与配置里有 13 处按**文件名**引用 `docs/*.md`（含管理后台给用户看的配置
提示文案），改名或搬文件不会有任何编译错误。

这个脚本把三件事变成可机械验证的：

1. **状态口径**：`docs/*.md` 与 `docs/research/*.md` 开头必须有一行状态横幅，类别
   取自固定词表（见 `STATUS_KINDS`）。横幅是文档自己的声明，脚本只检查它存在、
   可读、用词合法，**不检查内容是否属实**——那是评审的事。
2. **链接**：`docs/` 下每一处相对链接都要指向存在的文件（章节锚点不查）。
3. **引用**：源码、脚本、配置里出现的 `docs/<名>.md` 必须存在。

用法
====

    scripts/check-docs.py            # 只读检查；有问题退出码 1
    scripts/check-docs.py --list     # 打印每份文档的状态类别与日期，不判定
    scripts/check-docs.py --quiet    # 只打印失败项

为什么不在 CI 里：加一道门禁会让"新文档没写横幅"直接变红，影响的是所有会话。
2026-09-20 这一轮只把它写进 `docs/README.md` 的文档纪律，是否上门禁由用户决定。
"""

from __future__ import annotations

import argparse
import os
import re
import sys
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
DOCS_ROOT = REPO_ROOT / "docs"

# 状态横幅的类别词表。加词要同时改这里的注释和 docs/README.md 的同一张表。
STATUS_KINDS = {
    "现状": "描述今天已落地的行为，正文可被代码验证",
    "已拍板方案": "已定、尚未落地；落地进度看对应台账",
    "在办方案": "正在实施，正文随时可能被下一轮提交改写",
    "研究依据": "文献与公开资料的复核结论，不含本仓库实现声明",
    "台账": "按时间追加的迁移/收口记录，最新状态在文件末尾",
    "运维": "部署、配置、排障等操作性主题",
    "评审记录": "某一时刻的评审结论，不代表今天",
    "实验记录": "某一时刻的实验或线上观测，不代表今天",
    "设计快照": "过去某一轮的设计意图，未实施或只部分实施",
    "历史归档": "已被取代，保留作为取证",
}

BANNER_RE = re.compile(r"^\s*>?\s*\*\*状态：\*\*\s*(?P<kind>[^\s（(·]+)")
DATE_RE = re.compile(r"(20\d{2}-\d{2}-\d{2})")
LINK_RE = re.compile(r"\[[^\]]*\]\(([^)\s]+)\)")
CODE_DOC_REF_RE = re.compile(r"docs/[A-Za-z0-9._/-]+\.md")

# 这些目录是成批产出的记录集，按目录整体看待，不逐份要求横幅。
EXEMPT_DIR_PREFIXES = (
    "review-2026-09-17/",
    "review-yunxi-core-2026-09-17/",
    "review-yunxi-core-2026-09-18/",
)
EXEMPT_FILES = {"README.md"}

# 代码、脚本、配置里可能引用 docs/*.md 的位置。
CODE_SCAN_DIRS = ("crates", "plugins", "apps", "src", "scripts", "tools")
CODE_SCAN_SUFFIXES = (".rs", ".py", ".sh", ".json", ".toml", ".yml", ".yaml", ".md")


@dataclass
class DocStatus:
    path: Path
    kind: str | None
    date: str | None
    banner_line: int | None


def iter_docs() -> list[Path]:
    return sorted(p for p in DOCS_ROOT.rglob("*.md"))


def is_exempt(rel: Path) -> bool:
    if rel.as_posix() in EXEMPT_FILES:
        return True
    return any(rel.as_posix().startswith(prefix) for prefix in EXEMPT_DIR_PREFIXES)


def read_status(path: Path) -> DocStatus:
    """读前 25 行里的状态横幅。只认唯一一行 `> **状态：**`，避免正文里的引用被当声明。"""
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except UnicodeDecodeError:
        return DocStatus(path, None, None, None)
    for index, line in enumerate(lines[:25], start=1):
        match = BANNER_RE.match(line.strip())
        if match:
            date_match = DATE_RE.search(line)
            return DocStatus(path, match.group("kind"), date_match.group(1) if date_match else None, index)
    return DocStatus(path, None, None, None)


def check_status(quiet: bool) -> list[str]:
    problems: list[str] = []
    for path in iter_docs():
        rel = path.relative_to(DOCS_ROOT)
        if is_exempt(rel):
            continue
        status = read_status(path)
        if status.kind is None:
            problems.append(f"缺少状态横幅: docs/{rel}")
            continue
        if status.kind not in STATUS_KINDS:
            problems.append(
                f"状态类别不在词表内: docs/{rel} -> {status.kind!r}"
                f"（合法值：{'/'.join(STATUS_KINDS)}）"
            )
        if status.date is None:
            problems.append(f"状态横幅没有日期: docs/{rel}")
    return problems


def check_links(quiet: bool) -> list[str]:
    problems: list[str] = []
    for path in iter_docs():
        rel = path.relative_to(REPO_ROOT)
        text = path.read_text(encoding="utf-8", errors="replace")
        for target in LINK_RE.findall(text):
            if target.startswith(("http://", "https://", "mailto:", "#", "tel:")):
                continue
            clean = target.split("#", 1)[0]
            if not clean:
                continue
            # 本仓库的评审/设计文档用「绝对路径 + :行号」指向代码
            # （例如 `/Users/.../runtime/mod.rs:1794`）。那是给人点开的定位写法，
            # 不是相对链接：机器名与行号都不该由这个脚本裁决，跳过。
            if clean.startswith("/"):
                continue
            # `foo.rs:1794` 这类行号后缀同样剥掉，再判定存在性。
            clean = re.sub(r":\d+$", "", clean)
            if not clean:
                continue
            resolved = (path.parent / clean).resolve()
            if not resolved.exists():
                problems.append(f"链接指向不存在的文件: {rel} -> {target}")
    return problems


def check_code_refs(quiet: bool) -> list[str]:
    problems: list[str] = []
    seen: set[str] = set()
    for directory in CODE_SCAN_DIRS:
        base = REPO_ROOT / directory
        if not base.is_dir():
            continue
        for root, dirnames, filenames in os.walk(base):
            # 跳过构建产物与虚拟环境：tools/ 下有个带 playwright 的 .venv，
            # 它自带的 api.json 里出现的 docs/… 路径不是本仓库的引用。
            dirnames[:] = [
                d
                for d in dirnames
                if d not in {"target", "node_modules", ".git", ".venv", "venv", "__pycache__"}
            ]
            for name in filenames:
                if not name.endswith(CODE_SCAN_SUFFIXES):
                    continue
                file_path = Path(root) / name
                try:
                    text = file_path.read_text(encoding="utf-8", errors="replace")
                except OSError:
                    continue
                for reference in CODE_DOC_REF_RE.findall(text):
                    if reference in seen:
                        continue
                    seen.add(reference)
                    if not (REPO_ROOT / reference).exists():
                        problems.append(
                            f"代码引用了不存在的文档: {file_path.relative_to(REPO_ROOT)} -> {reference}"
                        )
    return problems


def list_status() -> int:
    width = max((len(str(p.relative_to(DOCS_ROOT))) for p in iter_docs()), default=10)
    missing = 0
    for path in iter_docs():
        rel = path.relative_to(DOCS_ROOT).as_posix()
        status = read_status(path)
        if status.kind is None:
            if not is_exempt(Path(rel)):
                missing += 1
            print(f"{rel:<{width}}  ——")
            continue
        print(f"{rel:<{width}}  {status.kind} · {status.date or '无日期'}")
    print()
    print(f"共 {len(iter_docs())} 份；非豁免文档中缺横幅 {missing} 份")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="核对 docs/ 的状态口径、链接与代码引用")
    parser.add_argument("--list", action="store_true", help="打印每份文档的状态类别与日期")
    parser.add_argument("--quiet", action="store_true", help="只打印失败项")
    args = parser.parse_args()

    if args.list:
        return list_status()

    problem_groups = [
        ("状态口径", check_status(args.quiet)),
        ("链接", check_links(args.quiet)),
        ("代码引用", check_code_refs(args.quiet)),
    ]
    total = sum(len(group) for _, group in problem_groups)
    for title, problems in problem_groups:
        if not problems:
            if not args.quiet:
                print(f"[ok] {title}")
            continue
        print(f"[!!] {title}（{len(problems)} 项）")
        for problem in problems:
            print(f"     {problem}")
    if total:
        print()
        print(f"共 {total} 项问题。状态横幅的写法见 docs/README.md 的「文档纪律」一节。")
        return 1
    if not args.quiet:
        print()
        print("docs/ 检查通过。")
    return 0


if __name__ == "__main__":
    sys.exit(main())
