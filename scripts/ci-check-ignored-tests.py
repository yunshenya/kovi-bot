#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""断言：**每条 `#[ignore]` 用例都被 CI 点名，或者在豁免清单里写明理由。**

# 为什么要有它

`#[ignore]` 是"这条用例要真库（或真模型 / 大资产），默认不跑"。它本身没问题，
问题是**没人再问它到底跑不跑**：`cargo test --workspace` 不会跑 `#[ignore]`，
于是"写了测试"和"有了门禁"是两件事，而后者只能靠 CI 里**按名字点**。

2026-09-26 数了一遍：`-p model --lib` 有 103 条 `#[ignore]`，CI 点名了 75 条，
**28 条从来没跑过**——里面有整组擦除用例、gag 账本、幂等初始化、执行层与心智存储的
契约。这与 AGENTS §1.0 记的两次事故是同一个形状：**没有门禁的测试等于没有测试**，
而"我以为它在跑"和"它真的在跑"差着一整批用例。

# 判据

1. 名单**从 cargo 抽**（`cargo test -p model --lib -- --ignored --list`），不解析源码：
   `#[ignore]` 上面可以挂别的属性、可以带理由字符串，正则数它一定会数漂。
2. "登记过"的口径**从 ci.yml 抽**（`ci-db-gate-names.py --coverage`）：只要 workflow 里
   点了名就算，含 Redis 步骤（本机没 Redis，但 CI 有）与不带 `--ignored` 的那批。
3. 剩下的每条必须出现在 `scripts/ignored-test-exemptions.txt` 里，**且理由非空**。
4. 豁免清单**不许有僵尸条目**：清单里写了、但它已经不在 `#[ignore]` 名单里（改名、
   删掉、或者已经接进 CI），一样报错。这一条与"有 schema、有文档、没有读者"是同一个
   病——清单自己也会腐坏，而腐坏的清单会让下一个人以为"这条是有意豁免的"。

# 范围

只查 `-p model --lib`：那是真库门禁逐条按名字跑的那个 target，也是本文件的判据能
从 cargo 拿到权威名单的那个 target。仓里另有 3 条 `#[ignore]` 在别的 target 里，
它们不在本门禁范围内（列在这里以防有人重新数一遍）：

- `crates/yunxi-core/src/model/intrinsic/minimind.rs` 两条：要随包的 0.1B 与 180MB
  视觉权重（`models/` 已 gitignore），一条只打印耗时；
- `plugins/model/tests/boundary_integration.rs` 一条：要 Redis；它**已经在 CI 里**
  （`Run black-box Redis integration test`，带 `--features integration-tests`）。

用法:
    python3 scripts/ci-check-ignored-tests.py
"""

from __future__ import annotations

import os
import subprocess
import sys

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
WORKFLOW_NAMES = os.path.join(REPO_ROOT, "scripts", "ci-db-gate-names.py")
EXEMPTIONS = os.path.join(REPO_ROOT, "scripts", "ignored-test-exemptions.txt")


def ignored_tests():
    """cargo 报的 `#[ignore]` 用例名单（权威，不解析源码）。"""
    result = subprocess.run(
        ["cargo", "test", "-p", "model", "--lib", "--locked", "--", "--ignored", "--list"],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        sys.exit("抽不出 #[ignore] 名单，cargo 退出码 {}:\n{}".format(result.returncode, result.stderr[-2000:]))
    names = {
        line.rsplit(": test", 1)[0]
        for line in result.stdout.splitlines()
        if line.endswith(": test")
    }
    if not names:
        # 一条都抽不到只可能是抽取坏了——那种"绿"最坏（看起来全查过，其实没查）。
        sys.exit("cargo 报了 0 条 #[ignore] 用例：解析坏了，这道门禁不跑")
    return names


def wired_tests():
    """ci.yml 里点过名的用例（含 Redis 步骤与不带 --ignored 的）。"""
    result = subprocess.run(
        [sys.executable, WORKFLOW_NAMES, "--coverage"],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        sys.exit("从 workflow 抽登记名单失败:\n{}".format(result.stderr[-2000:]))
    return {line.strip() for line in result.stdout.splitlines() if line.strip()}


def exemptions():
    """豁免清单：`名字<TAB>理由`，# 开头与空行跳过。返回 (名字 -> 理由, 问题列表)。"""
    entries = {}
    problems = []
    with open(EXEMPTIONS, encoding="utf-8") as handle:
        for number, raw in enumerate(handle, 1):
            line = raw.rstrip("\n")
            if not line.strip() or line.lstrip().startswith("#"):
                continue
            if "\t" not in line:
                problems.append("{}:{} 缺少制表符分隔的理由".format(EXEMPTIONS, number))
                continue
            name, reason = line.split("\t", 1)
            name, reason = name.strip(), reason.strip()
            if not name or not reason:
                problems.append("{}:{} 名字或理由为空".format(EXEMPTIONS, number))
                continue
            entries[name] = reason
    return entries, problems


def main():
    ignored = ignored_tests()
    wired = wired_tests()
    exempt, problems = exemptions()

    unwired = sorted(name for name in ignored if name not in wired and name not in exempt)
    stale = sorted(name for name in exempt if name not in ignored)

    for name in unwired:
        problems.append(
            "{}：既没在 ci.yml 里点名，也不在豁免清单里——加进 workflow，或写明为什么不跑".format(name)
        )
    for name in stale:
        problems.append(
            "{}：在豁免清单里，但它已经不是 #[ignore] 用例了（改名 / 删了 / 已接线）——请删掉这一行".format(name)
        )

    if problems:
        print("每条 #[ignore] 都必须有门禁或理由，下面这些没有：", file=sys.stderr)
        for problem in problems:
            print("  - {}".format(problem), file=sys.stderr)
        return 1

    print(
        "{} 条 #[ignore]：CI 点名 {} 条，豁免 {} 条（理由见 scripts/ignored-test-exemptions.txt）".format(
            len(ignored), len(ignored) - len(exempt), len(exempt)
        )
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
