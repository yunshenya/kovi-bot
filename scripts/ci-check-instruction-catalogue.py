#!/usr/bin/env python3
"""核对"每个指令类常量都在指令账本里登记过"。

## 为什么是**正向**检查，以及它覆盖什么、不覆盖什么

漏登记这件事犯过三次（三段生成式正文、工具轮两段），所以试着做成门禁。
**第一版从调用点反推正文**（扫每一处 `role: Roles::System` 的 `content:`），
变异测试当场戳穿它抓不住东西，已删——记在计划 §9.12。

这一版换方向：**不动调用点，只查常量定义**。

**覆盖**：`core_model.rs` 里每个指令类常量（名字以 `_INSTRUCTION` / `_PROMPT` /
`_STYLE` 结尾）都必须在 `host_instruction_catalogue()` 里出现。

**不覆盖**：**函数体里的内联字面量**——那正是前两次漏登记的形状之一
（工具结果回复那段当时就是字面量）。文本层面分不出"这是一段发给模型的指令"
和"这是一句普通字符串"，硬猜就会说谎，而**一个会说谎的门禁比没有更糟**：
它的绿会让人以为这一格有网。

所以这里只承诺一句窄但真的话：**"新提的指令常量不会漏登记"**。
内联字面量那一条仍靠人工核对（判据与做法见计划 §9.11）。

用法：scripts/ci-check-instruction-catalogue.py   （退出码 1 = 有常量没登记）
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
CORE_MODEL = REPO / "plugins/model/src/yunxi/core_model.rs"

#: 名字像指令、但**不当指令用**的常量。每一行都要写清为什么。
SKIP: dict[str, str] = {
    "INTRINSIC_GENERATION_SUFFIX": "生成模板的尾巴（chat 模板结构），不是给模型的指令",
}

NAME_PATTERN = re.compile(r"_(INSTRUCTION|PROMPT|STYLE)$")


def production_source() -> str:
    """只取 `#[cfg(test)]` 之前的代码。测试夹具不是生产正文。"""
    text = CORE_MODEL.read_text(encoding="utf-8")
    cut = text.find("\n#[cfg(test)]")
    return text if cut < 0 else text[:cut]


def registered_constants(source: str) -> set[str]:
    start = source.index("pub(super) fn host_instruction_catalogue()")
    end = source.index("\n}\n", start)
    names = re.findall(
        r'\(\s*"[a-z_0-9]+"\s*,\s*([A-Za-z_:0-9_]+)\s*,?\s*\)', source[start:end]
    )
    return {name.split("::")[-1] for name in names}


def instruction_constants(source: str) -> dict[str, str]:
    found: dict[str, str] = {}
    for match in re.finditer(
        r'const ([A-Z][A-Z0-9_]*): &str = "((?:[^"\\]|\\.)*)"', source
    ):
        name, text = match.group(1), match.group(2)
        if NAME_PATTERN.search(name):
            found[name] = text
    return found


def main() -> int:
    source = production_source()
    registered = registered_constants(source)
    constants = instruction_constants(source)
    missing = sorted(
        name for name in constants if name not in registered and name not in SKIP
    )

    print(f"指令类常量：{len(constants)} 个；账本引用：{len(registered)} 个常量")
    print(
        "覆盖范围：**新提的指令常量不会漏登记**。函数体里的内联字面量不在此列"
        "（那一条靠人工核对，见计划 §9.11/§9.12）。"
    )
    if not missing:
        print("全部登记在案（或已在 SKIP 里写明理由）。")
        return 0

    print()
    print("以下指令类常量**不在账本里**：")
    for name in missing:
        print(f"  {name} = {constants[name][:80]!r}")
    print()
    print("在 host_instruction_catalogue() 里补一行；确属误报就加进 SKIP 并写明理由。")
    print("没登记的正文会被请求审计算成'没人认领的 system 正文'——那是假告警，")
    print("而假告警会让人不再相信那道门。")
    return 1


if __name__ == "__main__":
    sys.exit(main())
