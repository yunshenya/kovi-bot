#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""抽出「本机跑得动的真库门禁」名单——**正本是 `.github/workflows/ci.yml`**。

# 为什么要有它

`scripts/ci-local.sh` 第 13 步要逐条跑 CI 那批 `--ignored --exact` 用例，而那份
名单以前是**手抄在脚本里的**。AGENTS §1.0 记的两次事故都是同一个形状：手写的清单
一定会变成子集，而"本地全绿"说的其实是那个子集。2026-09-26 实测：手抄的那 56 条
**漏了 CI 真在跑的 18 条**（`yunxi::erasure_tests` 六条、`yunxi::executive_store`
五条、`yunxi::world_model_store` 两条、`agent_tasks` / `reminders` /
`memory_migration` 五条）——它们从来没在本机这套里跑过。

所以名单改成**每次从 workflow 抽**：workflow 加一条，本机就多跑一条，没有第二份
要维护的东西。

# 口径

- 只收以 `--ignored` 跑的（那批要真库；不带 `--ignored` 的已经包含在
  `cargo test --workspace` 里）；
- 排除 env 里带 `REDIS_URL` 的步骤——本机没有 Redis 服务，塞进来只会把
  "缺服务"报成"测试红"。

# 解析方式

文本级，不引第三方 YAML（本仓库没有 PyYAML 依赖，也不该为一个 40 行的抽取器引）。
workflow 的形状是稳定的三种：

```
run: |
  ./scripts/ci-assert-tests-ran.sh <名字> \
    cargo test -p model --lib --locked \
    <名字> -- --ignored --exact

run: >-                    # 折叠标量：命令跨物理行，且**没有反斜杠**
  ./scripts/ci-assert-tests-ran.sh <名字>
  cargo test -p model --lib --locked
  <名字> -- --ignored --exact

run: |
  for test in \
    <名字> \
    <名字>
  do
    ./scripts/ci-assert-tests-ran.sh "$test" \
      cargo test -p model --lib --locked "$test" -- --ignored --exact
  done
```

判据是"**这条调用自己的命令窗口里有没有 `--ignored`**"：窗口 = 从这次调用到
**下一次调用**之前。这样 `>-` 折叠标量（没有反斜杠可折）也能认，而多个命令排在
同一个 `run: |` 里时也不会互相借旗标。注释行先整行丢掉——注释里出现过
`--ignored` 与用例名。

用法:
    python3 scripts/ci-db-gate-names.py             # 名单打到 stdout（按名字排序）
    python3 scripts/ci-db-gate-names.py --coverage  # **只要在 ci.yml 里被点名**就算，
                                                    # 含 Redis 步骤与不带 --ignored 的
                                                    # ——给"每条 #[ignore] 有没有登记"
                                                    # 那道门禁用（见 ci-check-ignored-tests.py）
"""

import re
import sys

WORKFLOW = ".github/workflows/ci.yml"

# 步骤标题行（`- name:` 的缩进是 6 空格）；`run:` 块都是它的子块。
STEP_RE = re.compile(r"^ {6}- name: (.*)$")
COMMENT_RE = re.compile(r"^\s*#")
# 续行：反斜杠 + 换行（`>-` 折叠标量没有反斜杠，所以不能只靠它）。
CONTINUATION_RE = re.compile(r"\\\n\s*")
CALL_RE = re.compile(r"ci-assert-tests-ran\.sh\s+(\S+)")
LOOP_RE = re.compile(r"for\s+test\s+in\s+(.*?)\s+do\b(.*?)\bdone", re.S)
LOOP_VAR = "$test"


def steps(text):
    """按 `      - name:` 切块，返回 [(标题, [行, …]), …]。"""
    found = []
    current = None
    for line in text.splitlines():
        if COMMENT_RE.match(line):
            # 注释里也会出现用例名与 `--ignored`，整行丢掉最省事。
            line = ""
        match = STEP_RE.match(line)
        if match:
            if current is not None:
                found.append(current)
            current = [match.group(1).strip(), []]
        elif current is not None:
            current[1].append(line)
    if current is not None:
        found.append(current)
    return found


def names_of(block, coverage=False):
    """一个步骤里的用例名。`block` 是它的行。

    `coverage=True` 时不看旗标：**只要在 ci.yml 里被点名就算登记过**，含 Redis 步骤
    与不带 `--ignored` 的那批。`scripts/ci-check-ignored-tests.py` 用它回答
    "这条 `#[ignore]` 在 workflow 里出现了没有"，与"本机跑得动哪几条"是两个问题。
    """
    body = CONTINUATION_RE.sub(" ", "\n".join(block))
    calls = list(CALL_RE.finditer(body))
    found = []
    for index, call in enumerate(calls):
        end = calls[index + 1].start() if index + 1 < len(calls) else len(body)
        if not coverage and "--ignored" not in body[call.start() : end]:
            continue
        name = call.group(1).strip("\"'")
        if name == LOOP_VAR:
            continue  # 循环里的名字由下面那段认
        found.append(name)
    for loop in LOOP_RE.finditer(body):
        if not coverage and "--ignored" not in loop.group(2):
            continue
        found.extend(loop.group(1).split())
    return found


def main():
    coverage = "--coverage" in sys.argv[1:]
    names = []
    skipped = []
    for title, block in steps(open(WORKFLOW, encoding="utf-8").read()):
        if "REDIS_URL" in "\n".join(block) and not coverage:
            skipped.append(title)
            continue
        names.extend(names_of(block, coverage=coverage))
    duplicates = sorted({name for name in names if names.count(name) > 1})
    if duplicates:
        # 同名跑两遍不是"更保险"：它说明 workflow 里有一份多余的清单（§1.0 那条）。
        print("同一个用例被登记了两次: {}".format(duplicates), file=sys.stderr)
        return 2
    for name in sorted(set(names)):
        print(name)
    if coverage:
        print(
            "# 共 {} 条：{} 里点过名的全部用例（含 Redis 步骤与不带 --ignored 的）".format(
                len(set(names)), WORKFLOW
            ),
            file=sys.stderr,
        )
    else:
        print(
            "# 共 {} 条（从 {} 抽）；跳过（要 Redis，本机没有）: {}".format(
                len(set(names)), WORKFLOW, "、".join(skipped) or "无"
            ),
            file=sys.stderr,
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
